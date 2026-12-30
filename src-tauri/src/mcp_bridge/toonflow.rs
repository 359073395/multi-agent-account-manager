//! A narrow, loopback-only media API. No JSON-RPC delegation or arbitrary path reads.
use super::{constant_time_eq, now_epoch_ms, read_http_body, write_http_response};
use crate::protocol_client::DirectUploadAttachment;
use crate::session_manager::SessionManager;
use crate::storage::{AccountsStoreFile, AuthState, GroupReplyStatus};
use base64::{engine::general_purpose::STANDARD, Engine as _};
use hmac::{Hmac, Mac};
use serde::Deserialize;
use serde_json::{json, Value};
use std::{collections::{HashMap, HashSet}, path::{Path, PathBuf},
  sync::{Arc, atomic::{AtomicU64, Ordering}}, time::{Duration, Instant}};
use tauri::AppHandle;
use tokio::{io::AsyncWriteExt, net::TcpStream, sync::{Mutex, Notify}};
use uuid::Uuid;

const MIB: usize = 1024 * 1024;
const BODY_LIMIT: usize = 82 * MIB;
const KEEP_MS: u64 = 86_400_000;
const MAX_JOBS: usize = 256;
mod scheduler;

pub(super) fn key(master: &str) -> String {
  let mut mac = Hmac::<sha2::Sha256>::new_from_slice(master.as_bytes()).expect("HMAC key");
  mac.update(b"diehao/toonflow/media/v1");
  format!("tf_{:x}", mac.finalize().into_bytes())
}

#[derive(Deserialize)]
struct Request {
  prompt: String,
  model: Option<String>,
  duration: Option<u32>,
  aspect_ratio: Option<String>,
  size: Option<String>,
  video_mode: Option<String>,
  #[serde(default)] images: Vec<String>,
  #[serde(default)] videos: Vec<String>,
  #[serde(default)] audios: Vec<String>,
}

struct Input {
  prompt: String,
  attachments: Vec<DirectUploadAttachment>,
}

fn parse(data: &[u8], kind: &str) -> Result<Input, &'static str> {
  let r: Request = serde_json::from_slice(data).map_err(|_| "请求格式错误")?;
  let video = kind == "video";
  if r.model.as_deref().is_some_and(|m| m != if video { "muse-video" } else { "muse-image" }) {
    return Err("模型与任务类型不匹配");
  }
  let text = r.prompt.trim();
  if text.is_empty() || text.chars().count() > 58000 { return Err("请输入 1–58000 字的提示词"); }
  let ratio = r.aspect_ratio.or(r.size).unwrap_or_else(|| if video { "9:16".into() } else { "1:1".into() });
  if !matches!(ratio.as_str(), "1:1" | "16:9" | "9:16" | "3:4" | "4:3" | "21:9") {
    return Err("不支持该画幅");
  }
  let seconds = r.duration.unwrap_or(6);
  if video && !(4..=30).contains(&seconds) { return Err("视频时长须为 4–30 秒"); }
  if r.images.len() + r.videos.len() + r.audios.len() > 6 { return Err("单次最多 6 个参考文件"); }
  if !video && !(r.videos.is_empty() && r.audios.is_empty()) { return Err("生图只支持图片参考"); }
  let mode = match r.video_mode.as_deref().unwrap_or("") {
    "" => "",
    "edit" | "extend" if r.videos.is_empty() => return Err("编辑或续拍需要参考视频"),
    "edit" => "编辑 @Video1 的原片内容，不续拍。",
    "extend" => "从 @Video1 结尾连续续拍。",
    _ => return Err("未知视频模式"),
  };
  let mut attachments = Vec::new();
  let mut legend = String::new();
  let mut total = 0;
  for (label, values) in [("Image", r.images), ("Video", r.videos), ("Audio", r.audios)] {
    for (index, value) in values.into_iter().enumerate() {
      let (mime, encoded) = value.strip_prefix("data:").and_then(|v| v.split_once(";base64,"))
        .ok_or("请使用叠号供应商上传本地或网络素材，接口仅接收 Base64 Data URL")?;
      let ext = match (label, mime) {
        ("Image", "image/png") => "png",
        ("Image", "image/jpeg" | "image/jpg") => "jpg",
        ("Image", "image/webp") => "webp",
        ("Image", "image/gif") => "gif",
        ("Video", "video/mp4") => "mp4",
        ("Video", "video/webm") => "webm",
        ("Video", "video/quicktime") => "mov",
        ("Audio", "audio/mpeg" | "audio/mp3") => "mp3",
        ("Audio", "audio/wav" | "audio/x-wav") => "wav",
        ("Audio", "audio/mp4") => "m4a",
        ("Audio", "audio/ogg") => "ogg",
        _ => return Err("素材格式和类型不匹配"),
      };
      if encoded.len() > 70_000_000 { return Err("单个参考文件过大"); }
      let size = STANDARD.decode(encoded).map_err(|_| "素材 Base64 无效")?.len();
      total += size;
      if size == 0 || size > 50 * MIB || total > 60 * MIB { return Err("文件不能为空，单个最多 50 MiB，合计最多 60 MiB"); }
      let tag = format!("{label}{}", index + 1);
      legend.push_str(&format!(" @{tag}=附件{}。", attachments.len() + 1));
      attachments.push(DirectUploadAttachment {
        name: format!("{tag}.{ext}"), mime_type: mime.into(), size,
        data_base64: encoded.into(), local_path: None, extracted_text: None,
      });
    }
  }
  let action = if video {
    format!("生成并返回一个 {seconds} 秒、{ratio}、720p 的真实动态 MP4 视频文件，不要幻灯片、脚本或定时任务。{mode}")
  } else {
    format!("生成并返回一张 {ratio} 的图片文件。")
  };
  Ok(Input { prompt: format!("{action}只使用本次提供的素材，忽略历史内容。{legend}\n{text}"), attachments })
}

#[derive(Clone)]
struct Asset {
  path: PathBuf,
  mime: &'static str,
  ticket: String,
}

fn cached_asset(root: &Path, filename: &str, kind: &str) -> Option<Asset> {
  use std::io::Read;
  if filename.is_empty() || filename.contains(['/', '\\', ':']) || filename.contains("..") { return None; }
  let path = root.join(filename);
  if !path.symlink_metadata().ok()?.file_type().is_file() { return None; }
  let mut head = [0; 12];
  std::fs::File::open(&path).ok()?.read_exact(&mut head).ok()?;
  let mime = SessionManager::detect_media_mime_from_magic(&head)?;
  if !matches!((kind, mime), ("image", "image/png" | "image/jpeg" | "image/gif" | "image/webp")
    | ("video", "video/mp4" | "video/webm")) { return None; }
  Some(Asset { path, mime, ticket: Uuid::new_v4().simple().to_string() })
}

enum State { Queued(u64), Running, Backoff, Ready(Asset), Failed(String) }
struct Job {
  kind: &'static str,
  account: String,
  started: u64,
  state: State,
  tried: HashSet<String>,
  bytes: usize,
  attempts: u32,
}
impl Job {
  fn new(kind: &'static str, bytes: usize, seq: u64) -> Self {
    Self { kind, account: String::new(), started: now_epoch_ms(), state: State::Queued(seq),
      tried: HashSet::new(), bytes, attempts: 0 }
  }

  fn active(&self) -> bool {
    matches!(self.state, State::Queued(_) | State::Running | State::Backoff)
  }

  fn response(&self, id: &str) -> Value {
    match &self.state {
      State::Queued(_) => json!({"id":id,"status":"queued","attempts":self.attempts}),
      State::Running | State::Backoff => json!({"id":id,"status":"processing","attempts":self.attempts}),
      State::Failed(reason) => json!({"id":id,"status":"failed","error":reason}),
      State::Ready(asset) => {
        if !asset.path.symlink_metadata().is_ok_and(|m| m.file_type().is_file() && m.len() >= 12) {
          return json!({"id":id,"status":"failed","error":"成片缓存已清理，请在叠号对应会话中找回原文件"});
        }
        let url = format!("/v1/media/{}", asset.ticket);
        json!({"id":id,"status":"completed","url":url,"mime_type":asset.mime,
               "result":{"url":url},"data":[{"url":url}]})
      }
    }
  }
}

#[derive(Default)]
pub(super) struct Adapter {
  jobs: Mutex<HashMap<String, Job>>,
  next_seq: AtomicU64,
  overload_until: AtomicU64,
  wake: Notify,
  // The listener can receive large base64 requests. Bound the number retained during upload.
  reading: Mutex<()>,
}

impl Adapter {
  pub(super) fn account_busy(&self, uuid: &str) -> bool {
    // Never wait on the jobs lock while holding the account store.
    self.jobs.try_lock().map_or(true, |jobs| jobs.values()
      .any(|j| matches!(j.state, State::Running) && j.account == uuid))
  }

  pub(super) fn stats(&self) -> Option<Value> {
    let jobs = self.jobs.try_lock().ok()?;
    let accounts: Vec<_> = jobs.values().filter(|j| matches!(j.state, State::Running))
      .map(|j| &j.account).collect();
    Some(json!({
      "running": accounts.len(), "accounts": accounts,
      "waiting": jobs.values().filter(|j| matches!(j.state, State::Queued(_))).count(),
      "backoff": jobs.values().filter(|j| matches!(j.state, State::Backoff)).count(),
    }))
  }

  async fn start(self: &Arc<Self>, app: AppHandle, mgr: Arc<SessionManager>,
                 kind: &'static str, input: Input) -> Result<Value, &'static str> {
    let now = now_epoch_ms();
    let mut jobs = self.jobs.lock().await;
    jobs.retain(|_, j| j.active() || now.saturating_sub(j.started) < KEEP_MS);
    let bytes = input.attachments.iter().map(|a| a.data_base64.len()).sum::<usize>() + input.prompt.len();
    if jobs.values().filter(|j| j.active()).map(|j| j.bytes).sum::<usize>() + bytes > 384 * MIB {
      return Err("排队中的参考素材过多，请等待部分任务完成");
    }
    if jobs.len() >= MAX_JOBS {
      if let Some(id) = jobs.iter().filter(|(_, j)| !j.active())
        .min_by_key(|(_, j)| j.started).map(|(id,_)| id.clone()) {
        jobs.remove(&id);
      } else { return Err("任务已满，请稍后再试"); }
    }
    let id = format!("tf_{}", Uuid::new_v4().simple());
    jobs.insert(id.clone(), Job::new(kind, bytes, self.next_seq.fetch_add(1, Ordering::Relaxed)));
    drop(jobs);
    let adapter = Arc::clone(self);
    let task_id = id.clone();
    tauri::async_runtime::spawn(async move {
      let result = Box::pin(adapter.run(&app, &mgr, &task_id, kind, input)).await;
      if let Some(job) = adapter.jobs.lock().await.get_mut(&task_id) {
        job.started = now_epoch_ms();
        job.state = match result {
          Ok(asset) => State::Ready(asset),
          Err(err) => State::Failed(err),
        };
      }
      adapter.wake.notify_waiters();
    });
    Ok(json!({"id":id,"status":"queued"}))
  }

  #[allow(clippy::too_many_arguments)]
  pub(super) async fn serve(self: &Arc<Self>, mut stream: TcpStream, app: AppHandle,
    mgr: Arc<SessionManager>, master: &str, token: &str, method: &str, path: &str,
    headers: &HashMap<String, String>, initial: Vec<u8>) -> Result<(), String> {
    // Toonflow retrieves the final URL without headers. Only opaque per-file tickets work here.
    if let Some(ticket) = path.strip_prefix("/v1/media/").filter(|_| matches!(method, "GET" | "HEAD")) {
      let asset = self.jobs.lock().await.values().find_map(|j| match &j.state {
        State::Ready(a) if a.ticket == ticket && now_epoch_ms().saturating_sub(j.started) < KEEP_MS => Some(a.clone()),
        _ => None,
      });
      if let Some(asset) = asset {
        if let Ok(file) = std::fs::File::open(&asset.path) {
          let size = file.metadata().map_err(|e| e.to_string())?.len();
          let header = format!("HTTP/1.1 200 OK\r\nContent-Type: {}\r\nContent-Length: {size}\r\nCache-Control: private, no-store\r\nX-Content-Type-Options: nosniff\r\nConnection: close\r\n\r\n", asset.mime);
          stream.write_all(header.as_bytes()).await.map_err(|e| e.to_string())?;
          if method == "GET" {
            let mut source = tokio::fs::File::from_std(file);
            tokio::io::copy(&mut source, &mut stream).await.map_err(|e| e.to_string())?;
          }
          return Ok(());
        }
      }
      return respond(&mut stream, "404 Not Found", json!({"error":"媒体不存在或已过期"})).await;
    }
    if !constant_time_eq(token, &key(master)) {
      return respond(&mut stream, "401 Unauthorized", json!({"error":"请在叠号设置复制 Toonflow 专用密钥"})).await;
    }
    if method == "GET" && path == "/v1/models" {
      return respond(&mut stream, "200 OK", json!({"data":[{"id":"muse-image"},{"id":"muse-video"}]})).await;
    }
    for (route, kind) in [("/v1/videos", "video"), ("/v1/images/tasks", "image")] {
      if method == "POST" && path == route {
        let Ok(_permit) = tokio::time::timeout(Duration::from_secs(10), self.reading.lock()).await else {
          return respond(&mut stream, "429 Too Many Requests", json!({"error":"正在接收参考素材，请稍后重试"})).await;
        };
        let bytes = match tokio::time::timeout(Duration::from_secs(45),
          read_http_body(&mut stream, headers, initial, BODY_LIMIT)).await {
          Ok(Ok(b)) => b,
          _ => return respond(&mut stream, "413 Payload Too Large", json!({"error":"请求过大或读取超时"})).await,
        };
        let parsed = parse(&bytes, kind);
        drop(bytes);
        let result = match parsed {
          Ok(input) => self.start(app, mgr, kind, input).await,
          Err(err) => Err(err),
        };
        return match result {
          Ok(value) => respond(&mut stream, "200 OK", value).await,
          Err(err) => respond(&mut stream, "400 Bad Request", json!({"error":err})).await,
        };
      }
      if let Some(id) = path.strip_prefix(route).and_then(|s| s.strip_prefix('/')).filter(|_| method == "GET") {
        let value = self.jobs.lock().await.get(id)
          .filter(|_| !id.contains(':'))
          .filter(|j| j.kind == kind && (j.active() || now_epoch_ms().saturating_sub(j.started) < KEEP_MS))
          .map(|j| j.response(id));
        if let Some(value) = value { return respond(&mut stream, "200 OK", value).await; }
      }
    }
    respond(&mut stream, "404 Not Found", json!({"error":"任务不存在或已过期"})).await
  }
}

async fn respond(stream: &mut TcpStream, status: &str, value: Value) -> Result<(), String> {
  write_http_response(stream, status, &value.to_string()).await.map_err(|e| e.to_string())
}

use scheduler::Failure;

fn failure_for(kind: &str, text: &str) -> Option<Failure> {
  use regex::Regex;
  use std::sync::LazyLock;
  static QUOTA: LazyLock<Regex> = LazyLock::new(|| Regex::new(concat!(
    r"(?i)滚动\s*24\s*小时[^。！？!?\n]{0,40}(耗尽|用完|用尽|上限|已满|不足|限额|同一额度周期|没法|无法|不能|没能|恢复后)|",
    r"(通道|额度|配额|限额|积分)[^。！？!?\n]{0,24}(耗尽|用完|用尽|达到?上限|已满|不足)|",
    r"额度恢复后(再|自动)?(生成|交付|重试|处理)|返回了?限额|仍在(耗尽|同一额度)周期|(没有|不再)重复探额度|",
    r"(今日|今天|24\s*小时|每日|每天)[^。！？!?\n]{0,18}(额度|配额|次数|限额)[^。！？!?\n]{0,14}(耗尽|用完|上限|已满|不足)|",
    r"((rolling\s*24[\s-]*h(our)?|daily|24[\s-]*h(our)?)\s*(video\s*)?(quota|limit|allowance|credits?)|quota)",
    r"\s*(is\s*)?(exhausted|reached|used\s*up|exceeded|depleted)|out\s*of\s*(credits?|quota)|\blimit\s*reached\b"
  )).unwrap());
  static BUSY: LazyLock<Regex> = LazyLock::new(|| Regex::new(concat!(
    r"(?i)\b50[234]\b|过载|超载|繁忙|拥挤|(服务|接口|后端|那边)[^。！？!?\n]{0,12}(不可用|无法使用|出错|返回了?(错误|不可用))|",
    r"暂时?不可用|\boverload(ed)?\b|temporarily unavailable|media_service_busy|\b(service|server|backend)\b[^.\n]{0,40}\b(unavailable|down|busy|error)\b"
  )).unwrap());
  let clean: String = text.chars().take(2000).collect();
  let low = clean.to_ascii_lowercase();
  if ["违规", "违反政策", "违反了政策", "违反使用政策", "违反了使用政策", "不允许生成",
      "违反安全", "违反了安全", "违反内容政策", "违反了内容政策", "content policy", "not allowed", "safety policy"]
    .iter().any(|s| low.contains(*s)) {
    return Some(Failure::Stop("Muse 未接受本次内容，请查看叠号回复并修改提示词"));
  }
  if crate::protocol_muse::classify_muse_video_limit(&clean).is_some() || QUOTA.is_match(&clean) {
    return if kind == "video" { Some(Failure::Limit(clean)) } else { Some(Failure::ImageLimit) };
  }
  if BUSY.is_match(&clean) && !["国家", "地区", "country", "region", "政策", "policy", "安全", "safety",
      "额度", "积分", "credit", "quota", "上限"].iter().any(|s| low.contains(*s)) {
    return Some(Failure::Busy);
  }
  if ["等待生成超时", "视频生成超时", "图片生成超时", "generation timed out", "generation_timeout"].iter().any(|s| low.contains(*s)) {
    return Some(Failure::Timeout);
  }
  if ["我不能生成", "我无法生成", "我无法为你生成", "我不能帮你生成", "拒绝生成", "无法满足这个请求",
      "i can't generate", "i cannot generate", "i can’t generate", "i can't help with that"]
    .iter().any(|s| low.contains(*s)) {
    return Some(Failure::Stop("Muse 未接受本次请求，请查看叠号回复"));
  }
  None
}

async fn generate(app: &AppHandle, mgr: &Arc<SessionManager>, account: &str,
                  kind: &str, input: &Input, active_id: &mut String) -> Result<Asset, Failure> {
  let provider = crate::providers::ProviderId::muse();
  let prompt = format!("[TF:{}] 仅作任务标记，不要在画面中显示。\n{}", Uuid::new_v4().simple(), input.prompt);
  // The snapshot is captured while the two messages are inserted under the manager lock.
  // Never fall back to an earlier assistant reply, even for two identical prompts.
  let reply_id = {
    let snapshot = Box::pin(mgr.send_direct_turn(
      app, "muse", account, &prompt, Some(input.attachments.clone()), Some(false), true,
    )).await.map_err(|_| Failure::Unavailable)?;
    let messages = &snapshot.cue_direct_chats.iter()
      .find(|c| c.account_uuid == account && c.provider_id.as_ref() == Some(&provider))
      .ok_or(Failure::Stop("叠号中未找到本次会话"))?.messages;
    match messages.as_slice() {
      [.., user, reply] if user.role == "user" && user.content == prompt && reply.role == "assistant" => reply.id.clone(),
      _ => return Err(Failure::Stop("无法匹配本次任务，请在叠号检查，勿重复提交")),
    }
  };
  active_id.clone_from(&reply_id);
  let mut last_sync = 0;
  loop {
    tokio::time::sleep(Duration::from_secs(2)).await;
    let (root, files, status, latest, failure) = {
      let locked = mgr.inner.lock().await;
      let chat = locked.store.cue_direct_chats.iter()
        .find(|c| c.account_uuid == account && c.provider_id.as_ref() == Some(&provider))
        .ok_or(Failure::Stop("叠号会话已关闭"))?;
      let msg = chat.messages.iter().rev().find(|m| m.id == reply_id).ok_or(Failure::Stop("任务消息已移出当前会话"))?;
      if msg.status == GroupReplyStatus::Error && msg.error.as_deref() == Some("Toonflow 任务已停止") {
        return Err(Failure::Stop("已在叠号停止生成"));
      }
      if msg.status == GroupReplyStatus::Error && msg.error.as_deref().and_then(crate::protocol_muse::session_issue).is_some() {
        return Err(Failure::Stop("Muse 需要网页确认，已暂停该账号。请在叠号「Muse 账号状态」中处理"));
      }
      let files = msg.media.iter().filter(|m| m.kind == kind).filter_map(|m| m.local_path.clone()).collect::<Vec<_>>();
      let latest = chat.messages.last().is_some_and(|m| m.id == reply_id);
      // A placeholder URL, failed download or invalid file must not mask a
      // terminal response. A valid file still wins below.
      let failure = if matches!(msg.status, GroupReplyStatus::Done | GroupReplyStatus::Error) {
        msg.error.as_deref().and_then(|s| failure_for(kind, s)).or_else(|| failure_for(kind, &msg.content))
      } else { None };
      (locked.app_data_dir.join("media_cache"), files, msg.status, latest, failure)
    };
    for filename in files {
      if let Some(asset) = cached_asset(&root, &filename, kind) { return Ok(asset); }
    }
    if let Some(failure) = failure { return Err(failure); }
    match status {
      GroupReplyStatus::NeedsAuth => return Err(Failure::Unavailable),
      GroupReplyStatus::Error => return Err(Failure::Stop("Muse 生成失败，请查看叠号对应会话")),
      GroupReplyStatus::WaitingApproval => return Err(Failure::Stop("请在叠号中处理本次确认请求")),
      GroupReplyStatus::Done if !latest => return Err(Failure::Stop("会话已更新，为避免串片已停止补拉")),
      GroupReplyStatus::Done if now_epoch_ms().saturating_sub(last_sync) >= 15_000 => {
        // A text receipt or a poster isn't a video. Sync the same reply, never submit twice.
        last_sync = now_epoch_ms();
        let _ = Box::pin(mgr.sync_muse_turn(app, &provider, account, &reply_id, Some(&prompt), Some(kind))).await;
      }
      _ => {}
    }
  }
}

#[cfg(test)]
mod tests {
  use super::*;

  #[test]
  fn toonflow_preserves_order_and_checks_limits() {
    let mut payload = json!({"prompt":"@Image1、@Image2 与 @Video1","duration":8,"aspect_ratio":"9:16",
      "video_mode":"extend","images":["data:image/png;base64,QQ==","data:image/jpeg;base64,Qg=="],
      "videos":["data:video/mp4;base64,Qw=="]});
    let input = parse(&serde_json::to_vec(&payload).unwrap(), "video").unwrap();
    assert!(input.prompt.contains("8 秒、9:16") && input.prompt.contains("续拍"));
    assert_eq!(input.attachments[1].name, "Image2.jpg");
    assert_eq!(input.attachments[2].name, "Video1.mp4");
    payload["images"] = json!(vec!["data:image/png;base64,QQ==";6]);
    assert!(parse(&serde_json::to_vec(&payload).unwrap(), "video").is_err());
    payload["images"] = json!(["file:///local"]);
    assert!(parse(&serde_json::to_vec(&payload).unwrap(), "video").is_err());
  }

  #[test]
  fn toonflow_never_serves_posters_as_movies_or_paths_as_tickets() {
    let dir = std::env::temp_dir().join(Uuid::new_v4().to_string());
    std::fs::create_dir(&dir).unwrap();
    std::fs::write(dir.join("sample.mp4"), b"\x89PNG\r\n\x1a\n1234").unwrap();
    assert!(cached_asset(&dir, "sample.mp4", "video").is_none());
    assert!(cached_asset(&dir, "../sample.mp4", "image").is_none());
    let asset = cached_asset(&dir, "sample.mp4", "image").unwrap();
    let job = Job { account: "private".into(), state: State::Ready(asset), ..Job::new("image", 0, 0) };
    let out = job.response("test");
    assert_eq!(out["data"][0]["url"], out["result"]["url"]);
    assert!(!out.to_string().contains("private") && !out.to_string().contains("sample.mp4"));
    assert_ne!(key("master"), "master");
    assert_ne!(key("master"), key("rotated"));
    std::fs::remove_file(dir.join("sample.mp4")).unwrap();
    let expired = job.response("test");
    assert_eq!(expired["status"], "failed");
    assert!(expired.get("url").is_none());
    std::fs::remove_dir(dir).unwrap();
  }
}
