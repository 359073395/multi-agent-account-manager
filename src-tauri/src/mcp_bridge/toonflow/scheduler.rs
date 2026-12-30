//! Account selection, leases and retry budgets for Toonflow. One job ID
//! survives every attempt. No account or slot is held during a retry delay.
use super::*;

type Jobs = HashMap<String, Job>;

#[cfg(test)]
mod tests {
  use super::*;
  const NOW: u64 = 10 * KEEP_MS;

  fn pool(ids: &[&str]) -> AccountsStoreFile {
    let mut store = AccountsStoreFile::default();
    for id in ids {
      let mut a: crate::storage::AccountRecord = serde_json::from_value(json!({
        "providerId":"muse","uuid":id,"alias":id,"createdAtMs":1
      })).unwrap();
      a.auth_state = AuthState::Authenticated;
      store.accounts.push(a);
    }
    store
  }

  #[test]
  fn toonflow_fifo_leases_are_exclusive_even_on_simultaneous_failover() {
    let mut store = pool(&["a", "b", "c", "d"]);
    let mut jobs = Jobs::from([
      ("one".into(), Job::new("video", 0, 1)), ("two".into(), Job::new("video", 0, 2)),
      ("three".into(), Job::new("image", 0, 3)),
    ]);
    assert_eq!(reserve(&mut store, &mut jobs, "two", NOW).unwrap(), None);
    assert_eq!(reserve(&mut store, &mut jobs, "one", NOW).unwrap().as_deref(), Some("a"));
    assert_eq!(reserve(&mut store, &mut jobs, "two", NOW).unwrap().as_deref(), Some("b"));
    assert_eq!(reserve(&mut store, &mut jobs, "three", NOW).unwrap(), None);
    jobs.remove("three");
    for (i, id) in ["one", "two"].iter().enumerate() {
      let j = jobs.get_mut(*id).unwrap();
      j.tried.insert(j.account.clone());
      j.state = State::Queued(4 + i as u64);
      store.accounts[i].video_quota_cooldown_until_ms = Some(NOW + 1000);
    }
    assert_eq!(reserve(&mut store, &mut jobs, "one", NOW).unwrap().as_deref(), Some("c"));
    assert_eq!(reserve(&mut store, &mut jobs, "two", NOW).unwrap().as_deref(), Some("d"));
    assert_eq!(jobs["two"].attempts, 2);
  }

  #[test]
  fn toonflow_parallel_retries_skip_the_other_attempts_failed_login() {
    let mut store = pool(&["a", "b", "c"]);
    let mut jobs = Jobs::from([
      ("one".into(), Job::new("video", 0, 1)),
      ("one:backup".into(), Job::new("video", 0, 2)),
    ]);
    assert_eq!(reserve(&mut store, &mut jobs, "one", NOW).unwrap().as_deref(), Some("a"));
    assert_eq!(reserve(&mut store, &mut jobs, "one:backup", NOW).unwrap().as_deref(), Some("b"));
    exclude_account(&mut jobs, "one", "a");
    exclude_account(&mut jobs, "one:backup", "b");
    jobs.get_mut("one").unwrap().state = State::Backoff;
    jobs.get_mut("one:backup").unwrap().state = State::Queued(3);
    store.accounts[2].video_completed_timestamps_ms = vec![NOW - 100];
    assert_eq!(reserve(&mut store, &mut jobs, "one:backup", NOW).unwrap().as_deref(), Some("c"));
    assert!(jobs["one"].tried.contains("b"));
  }

  #[test]
  fn toonflow_rotation_uses_24h_and_respects_modes_and_recovery() {
    let mut store = pool(&["busy", "old", "image", "off"]);
    store.settings.toonflow.image_only.push("image".into());
    store.settings.toonflow.excluded.push("off".into());
    store.accounts[0].video_completed_timestamps_ms = vec![NOW - 1000];
    store.accounts[1].video_completed_timestamps_ms = vec![NOW - KEEP_MS - 1, NOW - KEEP_MS];
    store.accounts[1].toonflow_usage.last_used_ms = NOW - 1;
    let jobs = Jobs::new();
    let mut job = Job::new("video", 0, 0);
    assert_eq!(available(&store, &jobs, &job, NOW).unwrap().as_deref(), Some("old"));
    store.accounts[0].video_quota_cooldown_until_ms = Some(NOW + 180_000);
    store.accounts[1].video_quota_cooldown_until_ms = Some(NOW + 90_000);
    assert!(available(&store, &jobs, &job, NOW).unwrap_err().contains("2 分钟"));
    assert_eq!(available(&store, &jobs, &job, NOW + 90_000).unwrap().as_deref(), Some("old"));
    job.tried.insert("old".into());
    assert!(available(&store, &jobs, &job, NOW + 90_000).is_err());
    job.kind = "image";
    store.accounts[0].auth_state = AuthState::Unknown;
    assert_eq!(available(&store, &jobs, &job, NOW).unwrap().as_deref(), Some("image"));
  }

  #[test]
  fn toonflow_session_holds_apply_to_both_media_and_preserve_account_modes() {
    use crate::storage::MuseSessionIssue::*;
    let mut store = pool(&["verify", "expired", "blocked", "paused", "new"]);
    for (a, issue) in store.accounts.iter_mut().zip([Verification, NeedsLogin, SiteBlocked, NeedsLogin]) {
      a.toonflow_usage.record_session(Some(issue), NOW);
    }
    store.settings.toonflow.excluded.push("paused".into());
    store.settings.toonflow.image_only.push("verify".into());
    store.accounts[4].auth_state = AuthState::Unknown;
    let jobs = Jobs::new();
    let image = Job::new("image", 0, 1);
    let video = Job::new("video", 0, 2);
    assert!(available(&store, &jobs, &image, NOW).is_err());
    assert!(available(&store, &jobs, &video, NOW).is_err());
    store.accounts[0].toonflow_usage.record_session(None, NOW + 1);
    store.accounts[3].toonflow_usage.record_session(None, NOW + 1);
    assert_eq!(available(&store, &jobs, &image, NOW + 1).unwrap().as_deref(), Some("verify"));
    assert!(available(&store, &jobs, &video, NOW + 1).is_err());
    store.accounts[1].toonflow_usage.record_session(None, NOW + 2);
    assert_eq!(available(&store, &jobs, &video, NOW + 2).unwrap().as_deref(), Some("expired"));
  }

  #[test]
  fn toonflow_network_holds_skip_legacy_failures_and_recover_without_spending_quota() {
    use crate::storage::MuseCheck;
    let mut store = pool(&["broken", "ok", "manual"]);
    store.settings.toonflow.excluded.push("manual".into());
    store.accounts[0].toonflow_usage.muse_health.result = Some(MuseCheck::ProxyError);
    let mut jobs = Jobs::from([
      ("image".into(), Job::new("image", 0, 1)), ("video".into(), Job::new("video", 0, 2)),
    ]);
    assert_eq!(reserve(&mut store, &mut jobs, "image", NOW).unwrap().as_deref(), Some("ok"));
    assert_eq!(reserve(&mut store, &mut jobs, "video", NOW).unwrap(), None);
    jobs.remove("image");
    store.accounts[1].toonflow_usage.muse_health.result = Some(MuseCheck::Timeout);
    assert!(reserve(&mut store, &mut jobs, "video", NOW).unwrap_err().contains("网络"));
    assert_eq!(store.accounts[0].toonflow_usage.use_count, 0);
    assert_eq!(jobs["video"].attempts, 0);
    assert!(store.accounts[0].video_quota_cooldown_until_ms.is_none());
    store.accounts[0].toonflow_usage.muse_health.result = Some(MuseCheck::Valid);
    assert_eq!(reserve(&mut store, &mut jobs, "video", NOW).unwrap().as_deref(), Some("broken"));
    assert_eq!(store.settings.toonflow.excluded, ["manual"]);
  }

  #[test]
  fn toonflow_distinguishes_quota_busy_timeout_and_receipts() {
    assert!(matches!(failure_for("video", "已达到每周视频生成数量上限"), Some(Failure::Limit(_))));
    assert!(matches!(failure_for("video", "视频服务过载（503）"), Some(Failure::Busy)));
    assert!(matches!(failure_for("video", "等待生成超时"), Some(Failure::Timeout)));
    assert!(matches!(failure_for("image", "图片额度不足"), Some(Failure::ImageLimit)));
    assert!(matches!(failure_for("video", "额度恢复后自动生成"), Some(Failure::Limit(_))));
    assert!(matches!(failure_for("video", "video service is overloaded"), Some(Failure::Busy)));
    assert!(matches!(failure_for("video", "违反政策，服务暂不可用"), Some(Failure::Stop(_))));
    assert!(matches!(failure_for("video", "这个内容违反了使用政策，我不能生成。"), Some(Failure::Stop(_))));
    assert!(matches!(failure_for("image", "图片生成超时"), Some(Failure::Timeout)));
    assert!(matches!(failure_for("video", "视频额度已用完，我无法生成。"), Some(Failure::Limit(_))));
    assert!(failure_for("video", "滚动 24 小时视频额度已恢复，视频已生成，等待附件加载。").is_none());
    assert!(failure_for("video", "正在生成，请等待 5 分钟").is_none());
  }
}

// The two branches belong to the same request. A failed login or timeout
// must not be retried by the other branch after its lease is released.
fn exclude_account(jobs: &mut Jobs, id: &str, account: &str) {
  let primary = id.strip_suffix(":backup").unwrap_or(id);
  let backup = format!("{primary}:backup");
  for branch in [primary, backup.as_str()] {
    if let Some(job) = jobs.get_mut(branch) { job.tried.insert(account.to_owned()); }
  }
}

pub(super) enum Failure {
  Limit(String),
  ImageLimit,
  Busy,
  Timeout,
  Unavailable,
  Stop(&'static str),
}

fn timeout_error(video: bool) -> String {
  if video { "未在时限内取到视频，请检查叠号中原任务，避免重复提交" }
  else { "未在时限内取到图片，请检查叠号中原任务，避免重复提交" }.into()
}

fn available(store: &AccountsStoreFile, jobs: &Jobs, job: &Job, now: u64) -> Result<Option<String>, String> {
  let cfg = &store.settings.toonflow;
  let video = job.kind == "video";
  let mut earliest: Option<u64> = None;
  let mut busy = false;
  let mut logged_in = false;
  let mut enabled = false;
  let mut network_held = false;
  let best = store.accounts.iter().filter(|a| {
    if !a.provider_id.is_muse() || a.auth_state != AuthState::Authenticated
      || a.toonflow_usage.session_issue.is_some()
      || cfg.excluded.contains(&a.uuid) { return false; }
    logged_in = true;
    if video && cfg.image_only.contains(&a.uuid) { return false; }
    enabled = true;
    if a.toonflow_usage.muse_health.network_held() {
      network_held = true;
      return false;
    }
    if video {
      if let Some(until) = a.video_quota_cooldown_until_ms.filter(|&t| t > now) {
        earliest = Some(earliest.unwrap_or(until).min(until));
        return false;
      }
    }
    if job.tried.contains(&a.uuid) { return false; }
    if jobs.values().any(|j| matches!(j.state, State::Running) && j.account == a.uuid)
      || store.cue_direct_chats.iter().any(|c| {
        c.provider_id.as_ref().is_some_and(|p| p.is_muse()) && c.account_uuid == a.uuid
          && c.messages.last().is_some_and(|m| super::super::is_reply_in_flight(m.status)
            || m.status == GroupReplyStatus::WaitingApproval)
      }) {
      busy = true;
      return false;
    }
    true
  }).min_by_key(|a| {
    let count = if video {
      a.video_completed_timestamps_ms.iter().filter(|&&ts| ts > now.saturating_sub(KEEP_MS)).count()
    } else { 0 };
    (count, a.toonflow_usage.last_used_ms, a.toonflow_usage.use_count)
  });
  if let Some(a) = best { return Ok(Some(a.uuid.clone())); }
  if busy { return Ok(None); }
  if !logged_in { return Err("没有可用的 Muse 账号，请在叠号「Muse 账号状态」检查登录、验证和暂停设置".into()); }
  if !enabled { return Err("当前账号均为仅生图，请在叠号的 Toonflow 设置中启用视频账号".into()); }
  if let Some(until) = earliest {
    let mins = (until - now).div_ceil(60_000);
    return Err(format!("其余可用视频账号都在冷却，最早约 {mins} 分钟后可再试"));
  }
  if network_held {
    return Err("暂无可分配账号，部分账号因网络异常暂停。请在叠号「Muse 账号状态」检查线路并点「立即巡检」".into());
  }
  Err("本次已尝试所有可用账号，请在叠号中检查任务记录".into())
}

// Called under both locks: another worker cannot claim the selected account
// between selection and assignment. Waiters blocked on other accounts can be bypassed.
fn reserve(store: &mut AccountsStoreFile, jobs: &mut Jobs, id: &str, now: u64) -> Result<Option<String>, String> {
  let Some(job) = jobs.get(id) else { return Err("任务不存在".into()); };
  let State::Queued(seq) = job.state else { return Err("任务已停止排队".into()); };
  let Some(account) = available(store, jobs, job, now)? else { return Ok(None); };
  if jobs.values().filter(|j| matches!(j.state, State::Running)).count() >= store.settings.toonflow.concurrency as usize
    || jobs.values().any(|j| matches!(j.state, State::Queued(n) if n < seq)
      && matches!(available(store, jobs, j, now), Ok(Some(_)))) {
    return Ok(None);
  }
  let job = jobs.get_mut(id).unwrap();
  job.account = account.clone();
  job.state = State::Running;
  job.attempts += 1;
  if let Some(a) = store.accounts.iter_mut().find(|a| a.provider_id.is_muse() && a.uuid == account) {
    a.toonflow_usage.last_used_ms = now;
    a.toonflow_usage.use_count = a.toonflow_usage.use_count.saturating_add(1);
  }
  Ok(Some(account))
}

impl Adapter {
  async fn acquire(&self, mgr: &SessionManager, id: &str, budget: &mut Option<Duration>) -> Result<String, String> {
    let start = Instant::now();
    loop {
      let wake = self.wake.notified();
      let wait = {
        let mut jobs = self.jobs.lock().await;
        let mut locked = mgr.inner.lock().await;
        if budget.is_some_and(|d| start.elapsed() >= d) {
          return Err("等待空闲账号超时，请减少并发任务或延长排队时间".into());
        }
        if let Some(account) = reserve(&mut locked.store, &mut jobs, id, now_epoch_ms())? {
          if let Some(d) = budget { *d = d.saturating_sub(start.elapsed()); }
          mgr.mark_store_dirty();
          self.wake.notify_waiters();
          return Ok(account);
        }
        Duration::from_millis(500)
      };
      let _ = tokio::time::timeout(wait, wake).await;
    }
  }

  pub(super) async fn run(&self, app: &AppHandle, mgr: &Arc<SessionManager>, id: &str,
                          kind: &str, input: Input) -> Result<Asset, String> {
    let cfg = mgr.inner.lock().await.store.settings.toonflow.clone();
    let mut queue = (cfg.queue_seconds > 0).then(|| Duration::from_secs(cfg.queue_seconds.into()));
    let primary = self.acquire(mgr, id, &mut queue).await?;
    let extra_id = format!("{id}:backup");
    let backup = if kind == "video" && cfg.hedge && self.overload_until.load(Ordering::Relaxed) > now_epoch_ms() {
      let mut jobs = self.jobs.lock().await;
      let mut locked = mgr.inner.lock().await;
      if jobs.len() >= MAX_JOBS { None } else {
        jobs.insert(extra_id.clone(), Job::new("video", 0, self.next_seq.fetch_add(1, Ordering::Relaxed)));
        // Only use spare capacity; do not queue behind or displace another job.
        let spare = reserve(&mut locked.store, &mut jobs, &extra_id, now_epoch_ms()).ok().flatten();
        if spare.is_none() { jobs.remove(&extra_id); }
        spare
      }
    } else { None };
    let mut first_reply = String::new();
    let Some(second) = backup else {
      return Box::pin(self.branch(app, mgr, id, kind, &input, primary, queue,
        cfg.quota_switches, &mut first_reply)).await;
    };
    let mut second_reply = String::new();
    let (result, cancel) = {
      let mut a = Box::pin(self.branch(app, mgr, id, kind, &input, primary, queue,
        cfg.quota_switches, &mut first_reply));
      let mut b = Box::pin(self.branch(app, mgr, &extra_id, kind, &input, second,
        Some(Duration::from_secs(5)), cfg.quota_switches, &mut second_reply));
      tokio::select! {
        result = &mut a => if result.is_ok() { (result, Some(false)) } else {
          self.release_branch(id).await;
          (b.await.or(result), None)
        },
        result = &mut b => if result.is_ok() { (result, Some(true)) } else {
          self.release_branch(&extra_id).await;
          (a.await, None)
        }
      }
    };
    if let Some(stop_first) = cancel {
      let (other, reply) = if stop_first { (id, first_reply) } else { (extra_id.as_str(), second_reply) };
      let account = self.jobs.lock().await.get(other).filter(|j| matches!(j.state, State::Running))
        .map(|j| j.account.clone());
      if let Some(uuid) = account.filter(|_| !reply.is_empty()) {
        let _ = Box::pin(mgr.cancel_direct_message(app, "muse", &uuid, &reply)).await;
      }
    }
    self.jobs.lock().await.remove(&extra_id);
    self.wake.notify_waiters();
    result
  }

  async fn release_branch(&self, id: &str) {
    if let Some(job) = self.jobs.lock().await.get_mut(id) { job.state = State::Backoff; }
    self.wake.notify_waiters();
  }

  #[allow(clippy::too_many_arguments)]
  async fn branch(&self, app: &AppHandle, mgr: &Arc<SessionManager>, id: &str,
    kind: &str, input: &Input, mut account: String, mut queue: Option<Duration>,
    mut switches: u8, reply_id: &mut String) -> Result<Asset, String> {
    let video = kind == "video";
    let mut remaining = Duration::from_secs(if video { 600 } else { 240 });
    let mut busy_retries = 3;
    let mut ordinary = 1;
    loop {
      let start = Instant::now();
      reply_id.clear();
      let result = tokio::time::timeout(remaining,
        Box::pin(generate(app, mgr, &account, kind, input, reply_id))).await;
      remaining = remaining.saturating_sub(start.elapsed());
      let failure = match result {
        Ok(Ok(asset)) => {
          if video { mgr.record_muse_video_success(app, &account).await; }
          return Ok(asset);
        }
        Ok(Err(err)) => err,
        Err(_) => {
          if !reply_id.is_empty() {
            let _ = Box::pin(mgr.cancel_direct_message(app, "muse", &account, reply_id)).await;
          }
          Failure::Timeout
        }
      };
      let busy = matches!(failure, Failure::Busy);
      if !busy {
        let mut jobs = self.jobs.lock().await;
        exclude_account(&mut jobs, id, &account);
      }
      match failure {
        Failure::Stop(reason) => return Err(reason.into()),
        Failure::Limit(_) | Failure::ImageLimit => {
          if let Failure::Limit(reason) = failure {
            mgr.cool_toonflow_video(app, &account, Some(&reason), false).await;
          }
          if switches == 0 || remaining.as_secs() < 60 {
            return Err("账号额度或地区不可用，切号次数已用完或剩余生成时间不足 60 秒".into());
          }
          switches -= 1;
        }
        Failure::Busy => {
          self.overload_until.store(now_epoch_ms() + 1_200_000, Ordering::Relaxed);
          if busy_retries == 0 || remaining.as_secs() < 200 {
            return Err("Muse 媒体服务繁忙，请稍后再试".into());
          }
          busy_retries -= 1;
        }
        Failure::Unavailable | Failure::Timeout => {
          if matches!(failure, Failure::Timeout) {
            if video {
              let recent = self.overload_until.load(Ordering::Relaxed) > now_epoch_ms();
              mgr.cool_toonflow_video(app, &account, None, recent).await;
            }
            if ordinary == 0 || remaining.as_secs() < 60 { return Err(timeout_error(video)); }
          } else if ordinary == 0 || remaining.is_zero() {
            return Err("Muse 登录或提交失败，请在叠号检查账号和代理".into());
          }
          ordinary -= 1;
        }
      }
      {
        let mut jobs = self.jobs.lock().await;
        let job = jobs.get_mut(id).ok_or("任务已失效")?;
        job.state = State::Backoff;
      }
      self.wake.notify_waiters();
      if busy {
        let pause = Duration::from_secs(20);
        tokio::time::sleep(pause).await;
        remaining = remaining.saturating_sub(pause);
      }
      let mut jobs = self.jobs.lock().await;
      jobs.get_mut(id).ok_or("任务已失效")?.state =
        State::Queued(self.next_seq.fetch_add(1, Ordering::Relaxed));
      drop(jobs);
      account = self.acquire(mgr, id, &mut queue).await?;
    }
  }
}
