// Offline smoke test: bun toonflow/contract.mjs (or Node 24+).
import { strict as assert } from "node:assert";
import { createServer } from "node:http";
import provider from "./diehao.ts";

const taskId = "tf_" + "a".repeat(32);
const ticket = "/v1/media/" + "e".repeat(32);
const apiKey = "tf_" + "b".repeat(64);
const requests = [];
let saved, fail = false, disconnected = false, queuePolls = 0;
let reads = 0, busyOnce = false, loseSubmit = false;
const realNow = Date.now;
let simulatedWait = 0;
const server = createServer(async (req, res) => {
  const reply = obj => {
    res.setHeader("Content-Type", "application/json");
    res.end(JSON.stringify(obj));
  };
  if (req.url === "/ref") {
    assert.equal(req.headers.authorization, undefined);
    res.setHeader("Content-Type", "image/png");
    res.end("reference");
    return;
  }
  if (req.url === ticket) {
    assert.equal(req.headers.authorization, undefined);
    res.end("asset");
    return;
  }
  assert.equal(req.headers.authorization, "Bearer " + apiKey);
  const video = req.url.startsWith("/v1/videos");
  const base = video ? "/v1/videos" : "/v1/images/tasks";
  if (req.method === "POST") {
    assert.equal(req.url, base);
    let data = "";
    for await (const chunk of req) data += chunk;
    requests.push(JSON.parse(data));
    if (loseSubmit) return req.socket.destroy();
    return reply({id:taskId, status:"queued"});
  }
  assert.equal(req.url, base + "/" + taskId);
  if (disconnected) return req.socket.destroy();
  if (busyOnce) {
    busyOnce=false;
    res.statusCode=503;
    return res.end("listener restarting");
  }
  if (fail) return reply({id:taskId, status:"failed", error:"任务失败"});
  if (queuePolls > 0) {
    queuePolls--;
    simulatedWait += 30 * 60 * 1000;
    return reply({id:taskId, status:"queued", attempts:1});
  }
  reply({id:taskId, status:"completed", url:ticket, mime_type:video ? "video/mp4" : "image/png"});
});
await new Promise(resolve => server.listen(0, "127.0.0.1", resolve));
try {
  const baseUrl = "http://127.0.0.1:" + server.address().port;
  // Bun may retry a stale keep-alive socket internally. Measure provider GETs
  // at the fetch boundary, and actual generation POSTs at the server.
  const ctx = {config:{baseUrl,apiKey}, tool:{fetch:(url,options) => {
    if (options.method === "GET") reads++;
    return fetch(url,options);
  }}, async saveTaskData(data) {saved=data;}};
  const still = {type:"url", url:baseUrl + "/ref"};
  const image = await provider.generateImage.call(ctx,{model:"muse-image",prompt:"水杯",images:[still]});
  assert.equal(image[0].mimeType,"image/png");
  assert.equal(requests[0].images[0],"data:"+"image/png;base64,"+btoa("reference"));
  const mixed = {model:"muse-video",prompt:"@Image1 和 @Image2，接 @Video1",ratio:"9:16",duration:8,
    firstFrame:still, images:[{type:"base64",data:"Qg==",mimeType:"image/jpeg"}],
    videos:[{type:"binary",data:new Uint8Array([1,2,3]),mimeType:"video/mp4"}],
    audios:[{type:"base64",data:"QQ==",mimeType:"audio/mpeg"}], other:{video_mode:"extend"}};
  disconnected=true;
  await assert.rejects(provider.generateVideo.call(ctx,mixed));
  assert.deepEqual(saved,{kind:"video",taskId});
  assert.equal(reads,4); // image once and three bounded reads of the video
  disconnected=false;
  busyOnce=true;
  // Simulate waiting half an hour for a replacement account. Polling must
  // not time out, post a duplicate or change the saved task ID.
  Date.now = () => realNow() + simulatedWait;
  queuePolls=1;
  const [video] = await provider.resumeTask.call(ctx,saved);
  Date.now = realNow;
  assert.equal(queuePolls,0);
  assert.equal(reads,7); // one transient interruption, queued, completed
  assert.equal(video.url,baseUrl+ticket);
  assert.equal(await (await fetch(video.url)).text(),"asset");
  assert.equal(requests[1].video_mode,"extend");
  assert.deepEqual(requests[1].images,[requests[0].images[0],"data:"+"image/jpeg;base64,"+btoa("B")]);
  assert.equal(requests[1].videos[0],"data:video/mp4;base64,AQID");
  assert.equal(requests[1].audios[0],"data:audio/mpeg;base64,QQ==");
  fail=true;
  await assert.rejects(provider.resumeTask.call(ctx,saved),{code:"MEDIA_TASK_FAILED"});
  assert.equal(reads,8);
  await assert.rejects(provider.resumeTask.call(ctx,null), /任务编号无效/);
  assert.equal(requests.length,2);
  loseSubmit=true;
  await assert.rejects(provider.generateVideo.call(ctx,{model:"muse-video",prompt:"cup"}));
  assert.equal(requests.length,3);
  const controller = new AbortController();
  let abortReads=0;
  const interrupted = {...ctx,signal:controller.signal,tool:{fetch:async () => {
    abortReads++;
    setTimeout(() => controller.abort(), 5);
    return Response.json({id:taskId,status:"processing"});
  }}};
  await assert.rejects(provider.resumeTask.call(interrupted,saved), {name:"AbortError"});
  assert.equal(abortReads,1);
  await assert.rejects(provider.generateVideo.call(ctx,{...mixed,images:Array(7).fill(still)}), /6 个/);
  await assert.rejects(provider.resumeTask.call({...ctx,config:{baseUrl:"https://example.org",apiKey}},saved),/本机/);
  assert.equal(requests.length,3);
  console.log("PASS: image, mixed references, bounded GET retries, 30 min queue, resume without resubmission, download, errors, limits, loopback");
} finally {
  Date.now = realNow;
  server.closeAllConnections?.();
  server.close();
}
