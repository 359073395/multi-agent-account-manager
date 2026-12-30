// Toonflow desktop media provider. Install this file in data/providers/.
type Kind = "image" | "video";
type Source =
  | { type: "url"; url: string; mimeType?: string }
  | { type: "binary"; data: Uint8Array; mimeType: string }
  | { type: "base64"; data: string; mimeType: string };
type Generation = {
  model: string; prompt: string; ratio?: string; duration?: number; resolution?: string;
  firstFrame?: Source; lastFrame?: Source; mask?: Source; images?: Source[];
  videos?: Source[]; audios?: Source[]; other?: { video_mode?: string };
};
type Task = {kind: Kind; taskId: string};
type Context = {
  config: {baseUrl?: string; apiKey?: string};
  tool: {fetch: typeof fetch};
  signal?: AbortSignal;
  saveTaskData?: (task: Task) => Promise<void>;
};

function connection(ctx: Context) {
  const base = (ctx.config.baseUrl || "http://127.0.0.1:19732").trim().replace(/\/+$/, "");
  if (!/^http:\/\/127\.0\.0\.1:\d{4,5}$/.test(base) || Number(base.split(":")[2]) > 65535)
    throw new Error("请从叠号复制本机服务地址，不要附加 /mcp 或 /v1");
  const key = ctx.config.apiKey?.trim();
  if (!key || !/^tf_[a-f0-9]{64}$/.test(key)) throw new Error("请从叠号设置复制 Toonflow 专用密钥");
  return {base, key};
}

function timeout(ctx: Context, ms: number) {
  const limit = AbortSignal.timeout(ms);
  return ctx.signal ? AbortSignal.any([ctx.signal, limit]) : limit;
}

async function media(ctx: Context, source: Source, defaultMime: string) {
  let mime = source.mimeType || defaultMime;
  let bytes: Uint8Array;
  if (source.type === "base64") {
    const raw = source.data.trim();
    return raw.startsWith("data:") ? raw : `data:${mime};base64,${raw}`;
  }
  if (source.type === "url") {
    if (source.url.startsWith("data:")) return source.url;
    if (!/^https?:\/\//i.test(source.url)) throw new Error("请在画布上重新上传参考素材");
    const response = await ctx.tool.fetch(source.url, {signal: timeout(ctx, 60000)});
    if (!response.ok) throw new Error(`参考素材读取失败：HTTP ${response.status}`);
    const hint = response.headers.get("content-type")?.split(";")[0].trim();
    if (hint && /^(image|audio|video)\//.test(hint)) mime = hint;
    bytes = new Uint8Array(await response.arrayBuffer());
  } else {
    bytes = source.data;
  }
  if (!bytes.length || bytes.length > 50 * 1024 * 1024) throw new Error("参考文件为空或超过 50 MiB");
  let value = "";
  for (let i = 0; i < bytes.length; i += 24576)
    value += btoa(String.fromCharCode(...bytes.subarray(i, i + 24576)));
  return `data:${mime};base64,${value}`;
}

async function request(ctx: Context, kind: Kind, id: string, body?: object) {
  const {base, key} = connection(ctx);
  const route = kind === "video" ? "/v1/videos" : "/v1/images/tasks";
  const response = await ctx.tool.fetch(base + route + (id ? "/" + encodeURIComponent(id) : ""), {
    method: body ? "POST" : "GET", signal: timeout(ctx, body ? 60000 : 15000), redirect: "error",
    headers: {Authorization: `Bearer ${key}`, "Content-Type": "application/json"},
    body: body ? JSON.stringify(body) : undefined,
  });
  if (!body && [429, 502, 503, 504].includes(response.status)) {
    throw new Error(`叠号暂时无法查询任务：HTTP ${response.status}`);
  }
  const data = await response.json() as {id?: string; status?: string; error?: string; url?: string; mime_type?: string};
  if (!response.ok || data.status === "failed") {
    throw Object.assign(new Error(data.error || `叠号请求失败：HTTP ${response.status}`), {code: "MEDIA_TASK_FAILED"});
  }
  return data;
}

function pause(ms: number, signal?: AbortSignal) {
  return new Promise<void>((resolve, reject) => {
    signal?.throwIfAborted();
    const stop = () => {
      clearTimeout(timer);
      reject(signal?.reason);
    };
    const timer = setTimeout(() => {
      signal?.removeEventListener("abort", stop);
      resolve();
    }, ms);
    signal?.addEventListener("abort", stop, {once:true});
  });
}

// A brief local listener restart must never turn into a second generation.
async function readTask(ctx: Context, kind: Kind, taskId: string) {
  for (let attempt = 0; ; attempt++) {
    ctx.signal?.throwIfAborted();
    try {
      return await request(ctx, kind, taskId);
    } catch (err) {
      ctx.signal?.throwIfAborted();
      if ((err as {code?:string})?.code === "MEDIA_TASK_FAILED" || attempt >= 2) throw err;
      await pause(1000 * (attempt + 1), ctx.signal);
    }
  }
}

async function poll(ctx: Context, task: Task) {
  const {base} = connection(ctx);
  if (!task || typeof task !== "object") throw new Error("叠号任务编号无效");
  const {kind, taskId} = task;
  if (!["image", "video"].includes(kind) || !/^tf_[a-f0-9]{32}$/.test(taskId)) throw new Error("叠号任务编号无效");
  // Only the server knows how much time a job spent waiting for an
  // account (including waits after switches). Never time those as generation.
  let remaining = kind === "video" ? 930000 : 630000;
  let previous = Date.now();
  while (remaining > 0) {
    ctx.signal?.throwIfAborted();
    const state = await readTask(ctx, kind, taskId);
    const now = Date.now();
    if (state.status !== "queued") remaining -= Math.max(0, now - previous);
    previous = now;
    if (state.id !== taskId) throw new Error("叠号任务编号不匹配");
    if (state.status === "completed") {
      if (!state.url || !/^\/v1\/media\/[a-f0-9]{32}$/.test(state.url) || !state.mime_type?.startsWith(kind + "/"))
        throw new Error("叠号没有返回正确的媒体文件");
      return [{mediaType: kind, type: "url" as const, url: base + state.url, mimeType: state.mime_type}];
    }
    if (state.status !== "queued" && state.status !== "processing") throw new Error("叠号返回了未知任务状态");
    await pause(3000, ctx.signal);
  }
  throw new Error("等待叠号超时，请先恢复查询原任务");
}

async function submit(ctx: Context, kind: Kind, input: Generation) {
  connection(ctx);
  ctx.signal?.throwIfAborted();
  if (input.model !== `muse-${kind}` || !input.prompt?.trim()) throw new Error("请选择 Muse 模型并输入提示词");
  if (input.lastFrame || input.mask) throw new Error("暂不支持指定尾帧或蒙版");
  const images = [...(input.firstFrame ? [input.firstFrame] : []), ...(input.images || [])];
  const videos = input.videos || [];
  const audios = input.audios || [];
  if (images.length + videos.length + audios.length > 6) throw new Error("图片、视频和音频合计最多 6 个");
  if (kind === "video" && input.resolution && input.resolution !== "720p") throw new Error("请选择 720p");
  const body: Record<string, unknown> = {
    model: input.model, prompt: input.prompt.trim(), aspect_ratio: input.ratio || (kind === "video" ? "9:16" : "1:1"),
  };
  if (kind === "video") {
    body.duration = input.duration ?? 6;
    if (input.other?.video_mode) body.video_mode = input.other.video_mode;
  }
  let length = 0;
  for (const [name, entries, mime] of [
    ["images", images, "image/png"], ["videos", videos, "video/mp4"], ["audios", audios, "audio/mpeg"],
  ] as const) {
    const refs = [];
    for (const source of entries) {
      const ref = await media(ctx, source, mime);
      length += ref.length;
      if (length > 80 * 1024 * 1024 + 1024) throw new Error("参考素材合计最多 60 MiB");
      refs.push(ref);
    }
    if (refs.length) body[name] = refs;
  }
  const result = await request(ctx, kind, "", body);
  if (!result.id || !/^tf_[a-f0-9]{32}$/.test(result.id)) throw new Error("叠号未返回有效任务编号");
  const task = {kind, taskId: result.id};
  await ctx.saveTaskData?.(task);
  return poll(ctx, task);
}

export default {
  id: "diehao",
  label: "叠号 · Muse 直连",
  version: "1.1.1",
  readme: "在叠号桌面版设置的 MCP 页面开启本地服务，复制地址和 Toonflow 专用密钥。最多 6 个参考文件，单个 50 MiB、合计 60 MiB。",
  rules: [
    {type:"input", field:"baseUrl", title:"叠号服务地址", value:"http://127.0.0.1:19732",
     props:{clearable:true, placeholder:"http://127.0.0.1:19732"}},
    {type:"input", field:"apiKey", title:"Toonflow 专用密钥", value:"",
     props:{type:"password", showPassword:true, autocomplete:"off", placeholder:"从叠号复制 tf_ 开头的密钥"},
     validate:[{required:true, message:"请填写专用密钥", trigger:"blur"}]},
  ],
  models: [
    {id:"muse-image", label:"叠号 · Muse 图片", type:"image", index:1,
     imageRatios:["1:1","9:16","16:9","3:4","4:3"], mode:["text","singleImage","multiReference"]},
    {id:"muse-video", label:"叠号 · Muse 视频", type:"video", index:2, audio:true,
     mode:["text","singleImage",["imageReference:6","videoReference:6","audioReference:6"]],
     durationResolutionMap:[{duration:[4,5,6,7,8,9,10,11,12,13,14,15,16,17,18,19,20,21,22,23,24,25,26,27,28,29,30],
       resolution:["720p"], ratio:["9:16","16:9","1:1","3:4","4:3","21:9"]}],
     rules:[{type:"select", field:"video_mode", title:"参考视频模式", value:"",
       options:[{label:"自动",value:""},{label:"编辑原视频",value:"edit"},{label:"从结尾续拍",value:"extend"}]}]},
  ],
  async generateImage(this: Context, request: Generation) { return submit(this, "image", request); },
  async generateVideo(this: Context, request: Generation) { return submit(this, "video", request); },
  async resumeTask(this: Context, data: Task) { return poll(this, data); },
};
