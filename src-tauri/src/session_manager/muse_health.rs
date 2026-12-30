//! Single-flight, read-only Muse session checks. A probe is not a sign-in or a renewal.
use super::*;
use crate::platform::CookieExpirySummary;
use crate::protocol_client::ProtocolOutcome;
use crate::protocol_muse::MuseAccountStatus;
use crate::storage::{MuseCheck, MuseSessionIssue};
use std::time::Duration;

#[derive(Clone, Default, Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct ScanStatus {
  running: bool,
  total: usize,
  checked: usize,
  skipped: usize,
  uncertain: usize,
  held: usize,
  finished_at_ms: u64,
}

struct Probe {
  result: MuseCheck,
  expiry: CookieExpirySummary,
  quota: Option<MuseAccountStatus>,
}

impl Probe {
  fn failed(result: MuseCheck) -> Self {
    Self { result, expiry: CookieExpirySummary::default(), quota: None }
  }
}

// Discard late replies after an account change, manual review or new job.
#[derive(PartialEq)]
struct Stamp {
  auth: u64,
  review: u64,
  uses: u64,
  expiry: Option<u64>,
  session_only: bool,
  lightweight: bool,
}

fn stamp(a: &AccountRecord) -> Option<Stamp> {
  let usage = &a.toonflow_usage;
  (a.provider_id.is_muse() && a.auth_state == AuthState::Authenticated && usage.session_issue.is_none())
    .then_some(Stamp {
      auth: a.auth_updated_at_ms, review: usage.session_checked_at_ms, uses: usage.use_count,
      expiry: a.cookie_expires_at_ms, session_only: a.cookie_session_only, lightweight: a.lightweight_chat,
    })
}

fn apply_check(a: &mut AccountRecord, before: &Stamp, probe: &Probe, now: u64) -> Option<MuseCheck> {
  let mut current = stamp(a)?;
  // A webview can record a new expiry while a quota request is in flight.
  // Keep that newer observation, and never apply an old rejection to it.
  let expiry_changed = current.expiry != before.expiry || current.session_only != before.session_only;
  current.expiry = before.expiry;
  current.session_only = before.session_only;
  if &current != before { return None; }
  let mut result = probe.result;
  if expiry_changed && matches!(result, MuseCheck::NeedsLogin | MuseCheck::Verification | MuseCheck::SiteBlocked) {
    return None;
  }
  let health = &mut a.toonflow_usage.muse_health;
  if result == MuseCheck::NeedsLogin {
    // A lone rejection can be a stale session read. Require separate rounds.
    if health.result != Some(MuseCheck::Recheck) || now.saturating_sub(health.checked_at_ms) < 60_000 {
      result = MuseCheck::Recheck;
    }
  }
  if result == MuseCheck::Valid {
    health.valid_at_ms = now;
    if !expiry_changed && (probe.expiry.expires_at_ms.is_some() || probe.expiry.session_only) {
      health.observe_expiry(a.cookie_expires_at_ms, probe.expiry.expires_at_ms, now);
      a.cookie_expires_at_ms = probe.expiry.expires_at_ms;
      a.cookie_session_only = probe.expiry.session_only;
    }
  }
  let issue = match result {
    MuseCheck::NeedsLogin => Some(MuseSessionIssue::NeedsLogin),
    MuseCheck::Verification => Some(MuseSessionIssue::Verification),
    MuseCheck::SiteBlocked => Some(MuseSessionIssue::SiteBlocked),
    _ => None,
  };
  if issue.is_some() { a.toonflow_usage.record_session(issue, now); }
  let health = &mut a.toonflow_usage.muse_health;
  health.result = Some(result);
  health.checked_at_ms = now;
  Some(result)
}

fn expiry_level(expiry: Option<u64>, now: u64) -> u8 {
  const DAY: u64 = 86_400_000;
  match expiry {
    Some(t) if t <= now => 3,
    Some(t) if t - now <= DAY => 2,
    Some(t) if t - now <= 7 * DAY => 1,
    _ => 0,
  }
}

#[cfg(test)]
mod tests {
  use super::*;

  fn logged_in() -> AccountRecord {
    let mut a: AccountRecord = serde_json::from_value(serde_json::json!({
      "providerId":"muse", "uuid":"test", "alias":"test", "createdAtMs":1,
      "toonflowUsage":{"useCount":12, "timeoutStreak":1},
      "cookieExpiresAtMs":500_000
    })).unwrap();
    a.auth_state = AuthState::Authenticated;
    a
  }

  #[test]
  fn toonflow_health_never_logs_out_on_missing_data_or_one_rejection() {
    let mut a = logged_in();
    let s = stamp(&a).unwrap();
    for (i, r) in [MuseCheck::NeedsLogin, MuseCheck::Unreachable, MuseCheck::Unreadable,
                   MuseCheck::NeedsLogin, MuseCheck::NeedsLogin].into_iter().enumerate() {
      apply_check(&mut a, &s, &Probe::failed(r), 10_000 + i as u64 * 20_000);
      assert!(a.toonflow_usage.session_issue.is_none());
    }
    apply_check(&mut a, &s, &Probe::failed(MuseCheck::NeedsLogin), 180_000);
    assert_eq!(a.toonflow_usage.session_issue, Some(MuseSessionIssue::NeedsLogin));
    assert_eq!(a.auth_state, AuthState::Authenticated);
    assert_eq!(a.cookie_expires_at_ms, Some(500_000));
    assert_eq!(a.toonflow_usage.use_count, 12);
    assert_eq!(a.toonflow_usage.timeout_streak, 1);
  }

  #[test]
  fn toonflow_health_late_result_cannot_clear_challenge_or_override_review_or_job() {
    let mut a = logged_in();
    let s = stamp(&a).unwrap();
    apply_check(&mut a, &s, &Probe::failed(MuseCheck::Verification), 10);
    assert_eq!(apply_check(&mut a, &s, &Probe::failed(MuseCheck::Valid), 11), None);
    assert_eq!(a.toonflow_usage.session_issue, Some(MuseSessionIssue::Verification));
    a.toonflow_usage.record_session(None, 12);
    assert_eq!(apply_check(&mut a, &s, &Probe::failed(MuseCheck::SiteBlocked), 15), None);
    let s = stamp(&a).unwrap();
    a.toonflow_usage.use_count += 1;
    assert_eq!(apply_check(&mut a, &s, &Probe::failed(MuseCheck::NeedsLogin), 20), None);
    assert!(a.toonflow_usage.session_issue.is_none());
  }

  #[test]
  fn toonflow_health_retains_fresh_browser_expiry_while_quota_loads() {
    let mut a = logged_in();
    let s = stamp(&a).unwrap();
    a.cookie_expires_at_ms = Some(950_000);
    let mut success = Probe::failed(MuseCheck::Valid);
    success.expiry.expires_at_ms = Some(500_000);
    assert_eq!(apply_check(&mut a, &s, &success, 1_000), Some(MuseCheck::Valid));
    assert_eq!(a.cookie_expires_at_ms, Some(950_000));
    assert_eq!(apply_check(&mut a, &s, &Probe::failed(MuseCheck::NeedsLogin), 2_000), None);
    assert_eq!(a.toonflow_usage.muse_health.result, Some(MuseCheck::Valid));
  }

  #[test]
  fn toonflow_health_tracks_real_expiry_changes_across_restarts() {
    let mut a = logged_in();
    for exp in [500_034, 900_000, 700_000] {
      let s = stamp(&a).unwrap();
      let mut p = Probe::failed(MuseCheck::Valid);
      p.expiry.expires_at_ms = Some(exp);
      apply_check(&mut a, &s, &p, 100);
    }
    let a: AccountRecord = serde_json::from_value(serde_json::to_value(a).unwrap()).unwrap();
    let h = &a.toonflow_usage.muse_health;
    assert_eq!(h.changes.len(), 2);
    assert_eq!((h.changes[0].from_ms, h.changes[0].to_ms), (900_000, 700_000));
    assert_eq!(expiry_level(None, 100), 0);
    assert_eq!(expiry_level(Some(100), 100), 3);
    assert_eq!(expiry_level(Some(86_400_100), 100), 2);
    assert_eq!(expiry_level(Some(604_800_100), 100), 1);
    assert_eq!(expiry_level(Some(604_800_101), 100), 0);
  }
}

impl SessionManager {
  fn scan_state(&self) -> std::sync::MutexGuard<'_, ScanStatus> {
    self.muse_scan.lock().unwrap_or_else(|e| e.into_inner())
  }

  pub(crate) fn muse_scan_status(&self) -> ScanStatus { self.scan_state().clone() }

  pub(crate) fn start_muse_scan(self: &Arc<Self>, app: &AppHandle, manual: bool) {
    {
      let mut status = self.scan_state();
      if status.running { return; }
      *status = ScanStatus { running: true, ..Default::default() };
    }
    let mgr = Arc::clone(self);
    let app = app.clone();
    tauri::async_runtime::spawn(async move {
      struct Guard<'a>(&'a SessionManager);
      impl Drop for Guard<'_> {
        fn drop(&mut self) { self.0.scan_state().running = false; }
      }
      let _guard = Guard(&mgr);
      mgr.run_muse_scan(&app, manual).await;
    });
  }

  fn scan_candidate(&self, locked: &InnerState, key: &AccountKey, manual: bool) -> Option<usize> {
    let settings = &locked.store.settings;
    if (!manual && settings.silent_sync_interval_mins == 0)
      || settings.toonflow.excluded.contains(&key.uuid)
      || (settings.isolate_same_proxy_keep_alive
        && !locked.active_slot.as_ref().is_some_and(|s| s.committed && &s.account_key == key))
      || locked.in_flight_group_members.keys().any(|k| base_account_key(k) == *key)
      || self.in_flight_protocol_muse.lock().map_or(true, |m| m.contains_key(key))
      || self.local_mcp.muse_account_busy(&key.uuid)
      || locked.store.cue_direct_chats.iter().any(|c| {
        c.account_uuid == key.uuid && c.provider_id.as_ref().is_some_and(|p| p.is_muse())
          && c.messages.last().is_some_and(|m| matches!(m.status, GroupReplyStatus::Queued
            | GroupReplyStatus::Sending | GroupReplyStatus::Streaming
            | GroupReplyStatus::Reconciling | GroupReplyStatus::WaitingApproval))
      })
    { return None; }
    locked.store.accounts.iter().position(|a| a.uuid == key.uuid && stamp(a).is_some())
  }

  async fn check_one_muse(&self, app: &AppHandle, key: &AccountKey, manual: bool) -> Option<MuseCheck> {
    let (before, proxy) = {
      let locked = self.inner.lock().await;
      let i = self.scan_candidate(&locked, key, manual)?;
      let a = &locked.store.accounts[i];
      (stamp(a)?, Self::resolve_account_effective_proxy(&locked.store, a))
    };
    let probe = match proxy {
      Ok(url) => self.probe_muse(app, key, url.as_ref()).await,
      Err(_) => Probe::failed(MuseCheck::ProxyError),
    };
    let mut locked = self.inner.lock().await;
    let i = self.scan_candidate(&locked, key, manual)?;
    let result = apply_check(&mut locked.store.accounts[i], &before, &probe, now_ms())?;
    if let Some(q) = probe.quota {
      Self::apply_quota_only_locked(&mut locked, key, q.quota_text, q.quota_percent, q.quota_detail, false);
    }
    if locked.store.accounts[i].toonflow_usage.session_issue.is_some() {
      locked.persist_or_notify(MessageWrites::Unchanged);
      self.emit_snapshot(app, &Self::snapshot_from_locked(&locked));
    }
    Some(result)
  }

  async fn run_muse_scan(&self, app: &AppHandle, manual: bool) {
    let keys: Vec<_> = {
      let locked = self.inner.lock().await;
      locked.store.accounts.iter().filter(|a| a.provider_id.is_muse())
        .map(|a| AccountKey { provider_id: a.provider_id.clone(), uuid: a.uuid.clone() }).collect()
    };
    self.scan_state().total = keys.len();
    for key in &keys {
      let result = self.check_one_muse(app, key, manual).await;
      {
        let mut status = self.scan_state();
        if result.is_some() { status.checked += 1; }
        match result {
          None => status.skipped += 1,
          Some(MuseCheck::Valid) => {}
          Some(MuseCheck::NeedsLogin | MuseCheck::Verification | MuseCheck::SiteBlocked) => status.held += 1,
          _ => status.uncertain += 1,
        }
      }
      if result.is_some() { tokio::time::sleep(Duration::from_millis(500)).await; }
    }
    if !keys.is_empty() { self.finish_muse_scan(app).await; }
    self.scan_state().finished_at_ms = now_ms();
  }

  async fn finish_muse_scan(&self, app: &AppHandle) {
    let status = self.muse_scan_status();
    let mut due = [0_usize; 4];
    let mut changed = false;
    let now = now_ms();
    let snap = {
      let mut locked = self.inner.lock().await;
      let store = &mut locked.store;
      for a in &mut store.accounts {
        if stamp(a).is_none() || store.settings.toonflow.excluded.contains(&a.uuid) { continue; }
        let level = expiry_level(a.cookie_expires_at_ms, now);
        let prev = &mut a.toonflow_usage.muse_health.alert_level;
        if level > *prev { due[level as usize] += 1; }
        changed |= level != *prev;
        *prev = level;
      }
      if status.checked == 0 && !changed { return; }
      locked.persist_or_notify(MessageWrites::Unchanged);
      Self::snapshot_from_locked(&locked)
    };
    self.emit_snapshot(app, &snap);
    let mut notes = Vec::new();
    for (n, text) in [(status.held, "个需处理"), (due[3], "个已到预计期限"),
                      (due[2], "个预计 24 小时内到期"), (due[1], "个预计 7 天内到期")] {
      if n > 0 { notes.push(format!("{n} {text}")); }
    }
    if !notes.is_empty() {
      self.notify_ai_reply(app, "alert", "Muse 登录巡检".into(),
        format!("{}。请查看「Muse 账号状态」。", notes.join("，")), None, None, None).await;
    }
  }

  async fn probe_muse(&self, app: &AppHandle, key: &AccountKey, proxy: Option<&Url>) -> Probe {
    let Some(url) = resolve_provider(&key.provider_id).filter(|s| s.info.enabled)
      .and_then(|s| Url::parse(&s.info.entry_url).ok()) else {
      return Probe::failed(MuseCheck::Unreadable);
    };
    // Reuse the bound profile. The temporary view is closed by the reader even
    // when reading fails. Do not cancel the reader mid-cleanup with a timeout.
    #[cfg(any(windows, target_os = "linux"))]
    let read = self.read_windows_cookies_for_url(app, key, url).await;
    #[cfg(target_os = "macos")]
    let read = match Uuid::parse_str(&key.uuid) {
      Ok(id) => platform::read_macos_cookies_for_url(app, id, url).await,
      Err(_) => return Probe::failed(MuseCheck::Unreadable),
    };
    let Ok((header, expiry)) = read else { return Probe::failed(MuseCheck::Unreadable); };
    if header.trim().is_empty() { return Probe::failed(MuseCheck::Unreadable); }
    let check = crate::protocol_muse::check_existing_session(proxy, &header, true);
    match tokio::time::timeout(Duration::from_secs(18), check).await {
      Ok(ProtocolOutcome::Ok(true)) => {
        // Slow billing data must not turn a successful login check into a timeout.
        let quota = tokio::time::timeout(Duration::from_secs(8),
          crate::protocol_muse::fetch_account_quota(proxy, &header)).await.ok();
        Probe { result: MuseCheck::Valid, expiry, quota }
      }
      Ok(ProtocolOutcome::NeedsAuth(_)) => Probe::failed(MuseCheck::NeedsLogin),
      Ok(ProtocolOutcome::FallbackWebView(err)) => Probe::failed(match crate::protocol_muse::session_issue(&err) {
        Some(MuseSessionIssue::Verification) => MuseCheck::Verification,
        Some(MuseSessionIssue::SiteBlocked) => MuseCheck::SiteBlocked,
        _ if err == "Muse 登录检查超时" => MuseCheck::Timeout,
        _ if proxy.is_some() && err == "Muse 连接失败" => MuseCheck::ProxyError,
        _ if err == "Muse 鉴权响应解析失败" => MuseCheck::Unexpected,
        _ if err.starts_with("Muse 鉴权请求失败: HTTP ") || err == "Muse 暂时无法确认登录状态" => MuseCheck::ServiceError,
        _ => MuseCheck::Unreachable,
      }),
      Err(_) => Probe::failed(MuseCheck::Timeout),
      _ => Probe::failed(MuseCheck::Unreachable),
    }
  }
}
