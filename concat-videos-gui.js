#!/usr/bin/env node
"use strict";

const http = require("http");
const fs = require("fs");
const os = require("os");
const path = require("path");
const crypto = require("crypto");
const { spawn, spawnSync } = require("child_process");

const {
  checkTools,
  probeVideo,
  parseRate,
  buildConcatCommand,
} = require("./concat-videos");

const PRESETS = [
  "ultrafast",
  "superfast",
  "veryfast",
  "faster",
  "fast",
  "medium",
  "slow",
  "slower",
  "veryslow",
];

const uploadsDir = path.join(os.tmpdir(), `concat-gui-uploads-${process.pid}`);
const allowedFiles = new Set();
let job = null;

function canon(filePath) {
  return path.resolve(filePath).toLowerCase();
}

function stamp() {
  return new Date()
    .toISOString()
    .replace(/[-:]/g, "")
    .replace("T", "-")
    .replace(/\..+$/, "");
}

function downloadsDir() {
  const dir = path.join(os.homedir(), "Downloads");
  return fs.existsSync(dir) ? dir : os.homedir();
}

function isUploadedPath(filePath) {
  const base = uploadsDir.toLowerCase() + path.sep;
  return canon(filePath).startsWith(base);
}

function cleanOldUploads() {
  const parent = os.tmpdir();
  for (const entry of fs.readdirSync(parent, { withFileTypes: true })) {
    if (!entry.isDirectory()) continue;
    if (!entry.name.startsWith("concat-gui-uploads-")) continue;
    const full = path.join(parent, entry.name);
    if (full === uploadsDir) continue;
    try {
      fs.rmSync(full, { recursive: true, force: true });
    } catch {
      /* ignore stale directories */
    }
  }
}

function ensureUploadsDir() {
  cleanOldUploads();
  fs.mkdirSync(uploadsDir, { recursive: true });
}

function fileInfo(filePath) {
  const resolved = path.resolve(filePath);
  const stat = fs.statSync(resolved, { throwIfNoEntry: false });
  if (!stat || !stat.isFile()) {
    throw new Error("파일을 찾을 수 없습니다.");
  }

  const info = probeVideo(resolved);
  const fps = parseRate(info.video.avg_frame_rate, 0);

  return {
    path: resolved,
    name: path.basename(resolved),
    size: stat.size,
    duration: info.duration,
    width: info.video.width,
    height: info.video.height,
    vcodec: info.video.codec_name,
    acodec: info.audio ? info.audio.codec_name : null,
    fps: fps ? Number(fps.toFixed(2)) : null,
    uploaded: isUploadedPath(resolved),
  };
}

function sendJson(res, status, payload) {
  const body = Buffer.from(JSON.stringify(payload), "utf8");
  res.writeHead(status, {
    "Content-Type": "application/json; charset=utf-8",
    "Content-Length": body.length,
    "Cache-Control": "no-store",
  });
  res.end(body);
}

function sendText(res, status, text, type = "text/plain; charset=utf-8") {
  const body = Buffer.from(text, "utf8");
  res.writeHead(status, {
    "Content-Type": type,
    "Content-Length": body.length,
  });
  res.end(body);
}

function readJson(req) {
  return new Promise((resolve, reject) => {
    const chunks = [];
    let size = 0;

    req.on("data", (chunk) => {
      size += chunk.length;
      if (size > 5 * 1024 * 1024) {
        reject(new Error("요청이 너무 큽니다."));
        req.destroy();
        return;
      }
      chunks.push(chunk);
    });
    req.on("end", () => {
      try {
        const raw = Buffer.concat(chunks).toString("utf8");
        resolve(raw ? JSON.parse(raw) : {});
      } catch {
        reject(new Error("잘못된 요청 형식입니다."));
      }
    });
    req.on("error", reject);
  });
}

function psQuote(value) {
  return `'${String(value).replace(/'/g, "''")}'`;
}

function runPowerShell(script) {
  const preamble = [
    "[Console]::OutputEncoding = New-Object System.Text.UTF8Encoding $false",
    "$OutputEncoding = [Console]::OutputEncoding",
    "Add-Type -AssemblyName System.Windows.Forms",
  ].join("; ");

  const result = spawnSync(
    "powershell.exe",
    [
      "-NoProfile",
      "-STA",
      "-ExecutionPolicy", "Bypass",
      "-Command",
      `${preamble}; ${script}`,
    ],
    { encoding: "utf8", windowsHide: true }
  );

  if (result.error) {
    throw new Error(`PowerShell 실행 실패: ${result.error.message}`);
  }
  if (result.status !== 0) {
    throw new Error((result.stderr || "대화상자를 열 수 없습니다.").trim());
  }
  return result.stdout
    .split(/\r?\n/)
    .map((line) => line.trim())
    .filter(Boolean);
}

const OWNER_FORM =
  "$owner = New-Object System.Windows.Forms.Form; " +
  "$owner.TopMost = $true; $owner.ShowInTaskbar = $false; " +
  "$owner.WindowState = [System.Windows.Forms.FormWindowState]::Minimized; " +
  "$owner.Show();";

const CLOSE_OWNER = "$owner.Close();";

function pickFiles() {
  const script =
    OWNER_FORM +
    " $d = New-Object System.Windows.Forms.OpenFileDialog; " +
    "$d.Title = 'Select videos'; $d.Multiselect = $true; " +
    "$d.Filter = 'Video files|*.mp4;*.mov;*.mkv;*.avi;*.webm;*.m4v;*.ts;*.flv;*.wmv;*.mpg;*.mpeg|All files|*.*'; " +
    "if ($d.ShowDialog($owner) -eq [System.Windows.Forms.DialogResult]::OK) { $d.FileNames | ForEach-Object { Write-Output $_ } }; " +
    CLOSE_OWNER;

  return runPowerShell(script);
}

function saveFileAs(suggested) {
  const full = suggested ? path.resolve(suggested) : "";
  const dir = full ? path.dirname(full) : "";
  const name = full ? path.basename(full) : "merged.mp4";

  const script =
    OWNER_FORM +
    " $d = New-Object System.Windows.Forms.SaveFileDialog; " +
    "$d.Title = 'Save concatenated video'; " +
    "$d.Filter = 'MP4 video|*.mp4|All files|*.*'; " +
    `$d.FileName = ${psQuote(name)}; ` +
    (dir ? `$d.InitialDirectory = ${psQuote(dir)}; ` : "") +
    "$d.OverwritePrompt = $true; " +
    "if ($d.ShowDialog($owner) -eq [System.Windows.Forms.DialogResult]::OK) { Write-Output $d.FileName }; " +
    CLOSE_OWNER;

  const lines = runPowerShell(script);
  return lines[0] || null;
}

function injectProgress(args) {
  const copy = args.slice();
  const index = copy.indexOf("-hide_banner");
  copy.splice(index >= 0 ? index + 1 : 0, 0, "-progress", "pipe:1", "-nostats");
  return copy;
}

function startJob({ inputs, output, mode, crf, preset }) {
  const probes = inputs.map(probeVideo);
  const command = buildConcatCommand(
    { inputs, output, mode, crf, preset },
    probes
  );

  const child = spawn("ffmpeg", injectProgress(command.args), {
    windowsHide: true,
  });

  job = {
    child,
    outputPath: output,
    listPath: command.listPath,
    reencoded: command.reencoded,
    running: true,
    cancelled: false,
    percent: 0,
    outTime: 0,
    totalDuration: probes.reduce((sum, p) => sum + (p.duration || 0), 0),
    startedAt: Date.now(),
    output: null,
    error: null,
    log: [],
  };

  let stdoutBuffer = "";
  let stderrBuffer = "";

  child.stdout.setEncoding("utf8");
  child.stdout.on("data", (chunk) => {
    stdoutBuffer += chunk;
    const lines = stdoutBuffer.split(/\r?\n/);
    stdoutBuffer = lines.pop();
    for (const line of lines) {
      const eq = line.indexOf("=");
      if (eq < 0) continue;
      const key = line.slice(0, eq);
      const value = line.slice(eq + 1);
      if (key === "out_time_us" || key === "out_time_ms") {
        const us = Number(value);
        if (Number.isFinite(us) && us >= 0) job.outTime = us / 1e6;
      }
      if (key === "progress" && value === "end") {
        job.outTime = job.totalDuration;
      }
    }
    updatePercent();
  });

  child.stderr.setEncoding("utf8");
  child.stderr.on("data", (chunk) => {
    stderrBuffer += chunk;
    const lines = stderrBuffer.split(/\r?\n/);
    stderrBuffer = lines.pop();
    for (const line of lines) {
      if (!line.trim()) continue;
      job.log.push(line);
      if (job.log.length > 100) job.log.shift();
    }
  });

  child.on("error", (error) => {
    finishJob(null, error.message);
  });

  child.on("close", (code) => {
    finishJob(code);
  });

  return { reencoded: command.reencoded };
}

function updatePercent() {
  if (!job) return;
  if (!(job.totalDuration > 0)) {
    job.percent = 0;
    return;
  }
  const raw = (job.outTime / job.totalDuration) * 100;
  job.percent = Math.max(0, Math.min(99.9, raw));
}

function finishJob(code, errorMessage) {
  if (!job) return;

  if (job.listPath) {
    try {
      fs.rmSync(job.listPath, { force: true });
    } catch {
      /* ignore */
    }
    job.listPath = null;
  }

  job.running = false;
  job.child = null;

  if (code === 0 && !job.cancelled) {
    job.percent = 100;
    job.output = job.outputPath;
    job.error = null;
    allowedFiles.add(canon(job.outputPath));
  } else {
    job.output = null;
    job.error = job.cancelled
      ? "사용자가 작업을 취소했습니다."
      : errorMessage || `ffmpeg가 비정상 종료되었습니다 (코드 ${code}).`;
    try {
      fs.rmSync(job.outputPath, { force: true });
    } catch {
      /* ignore */
    }
  }
}

function statusPayload() {
  if (!job) {
    return { running: false, idle: true };
  }
  return {
    running: job.running,
    idle: false,
    percent: Math.round(job.percent * 10) / 10,
    output: job.output,
    error: job.error,
    log: job.log.join("\n"),
    reencoded: job.reencoded,
    elapsed: Math.round((Date.now() - job.startedAt) / 1000),
  };
}

function serveVideo(req, res, filePath) {
  const stat = fs.statSync(filePath, { throwIfNoEntry: false });
  if (!stat || !stat.isFile()) {
    sendJson(res, 404, { error: "파일이 없습니다." });
    return;
  }

  const ext = path.extname(filePath).toLowerCase();
  const type =
    ext === ".webm"
      ? "video/webm"
      : ext === ".mkv"
        ? "video/x-matroska"
        : "video/mp4";

  const range = req.headers.range;
  if (range) {
    const match = /^bytes=(\d*)-(\d*)$/.exec(range);
    if (!match) {
      res.writeHead(416, { "Content-Range": `bytes */${stat.size}` });
      res.end();
      return;
    }
    const start = match[1] ? Number(match[1]) : 0;
    const end = match[2] ? Number(match[2]) : stat.size - 1;
    if (start > end || end >= stat.size) {
      res.writeHead(416, { "Content-Range": `bytes */${stat.size}` });
      res.end();
      return;
    }
    res.writeHead(206, {
      "Content-Type": type,
      "Content-Length": end - start + 1,
      "Content-Range": `bytes ${start}-${end}/${stat.size}`,
      "Accept-Ranges": "bytes",
    });
    fs.createReadStream(filePath, { start, end }).pipe(res);
    return;
  }

  res.writeHead(200, {
    "Content-Type": type,
    "Content-Length": stat.size,
    "Accept-Ranges": "bytes",
  });
  fs.createReadStream(filePath).pipe(res);
}

async function handleRequest(req, res) {
  const url = new URL(req.url, "http://127.0.0.1");
  const route = `${req.method} ${url.pathname}`;

  if (route === "GET /" || route === "GET /index.html") {
    const html = fs.readFileSync(
      path.join(__dirname, "concat-videos-gui.html")
    );
    res.writeHead(200, {
      "Content-Type": "text/html; charset=utf-8",
      "Content-Length": html.length,
      "Cache-Control": "no-store",
    });
    res.end(html);
    return;
  }

  if (route === "GET /favicon.ico") {
    res.writeHead(204);
    res.end();
    return;
  }

  if (route === "GET /api/status") {
    sendJson(res, 200, statusPayload());
    return;
  }

  if (route === "POST /api/probe") {
    const body = await readJson(req);
    const paths = Array.isArray(body.paths)
      ? body.paths.filter((p) => typeof p === "string" && p.trim())
      : [];
    if (!paths.length) {
      sendJson(res, 400, { error: "파일 경로가 없습니다." });
      return;
    }

    const items = [];
    const errors = [];
    for (const filePath of paths) {
      try {
        const item = fileInfo(filePath);
        allowedFiles.add(canon(item.path));
        items.push(item);
      } catch (error) {
        errors.push(`${path.basename(filePath)}: ${error.message}`);
      }
    }

    sendJson(res, 200, { items, errors, downloadsDir: downloadsDir() });
    return;
  }

  if (route === "POST /api/pick") {
    const files = pickFiles();
    sendJson(res, 200, { paths: files });
    return;
  }

  if (route === "POST /api/save") {
    const body = await readJson(req);
    const selected = saveFileAs(body.suggested);
    sendJson(res, 200, { path: selected });
    return;
  }

  if (route === "PUT /api/upload") {
    const rawName = url.searchParams.get("name") || "video.mp4";
    const safeName =
      path
        .basename(rawName)
        .replace(/[<>:"/\\|?*\u0000-\u001f]/g, "_")
        .slice(-120) || "video.mp4";
    const dest = path.join(
      uploadsDir,
      `${Date.now()}-${crypto.randomBytes(4).toString("hex")}-${safeName}`
    );

    const writeStream = fs.createWriteStream(dest);
    let failed = false;

    const cleanup = () => {
      if (failed) return;
      failed = true;
      writeStream.destroy();
      fs.rm(dest, { force: true }, () => {});
    };

    req.on("aborted", cleanup);
    req.on("error", cleanup);
    writeStream.on("error", (error) => {
      cleanup();
      if (!res.headersSent) sendJson(res, 500, { error: error.message });
    });
    writeStream.on("finish", () => {
      if (failed) return;
      allowedFiles.add(canon(dest));
      sendJson(res, 200, { path: dest });
    });

    req.pipe(writeStream);
    return;
  }

  if (route === "POST /api/concat") {
    if (job && job.running) {
      sendJson(res, 409, { error: "이미 작업이 진행 중입니다." });
      return;
    }

    const body = await readJson(req);
    const inputs = Array.isArray(body.inputs)
      ? body.inputs.filter((p) => typeof p === "string" && p.trim())
      : [];
    const output =
      typeof body.output === "string" ? body.output.trim() : "";

    if (inputs.length < 2) {
      sendJson(res, 400, { error: "영상을 2개 이상 선택하세요." });
      return;
    }
    if (!output) {
      sendJson(res, 400, { error: "출력 파일 경로를 입력하세요." });
      return;
    }

    const resolvedOutput = path.resolve(output);
    for (const input of inputs) {
      if (canon(input) === canon(resolvedOutput)) {
        sendJson(res, 400, {
          error: "출력 파일은 입력 영상과 다른 경로여야 합니다.",
        });
        return;
      }
    }

    for (const input of inputs) {
      const stat = fs.statSync(input, { throwIfNoEntry: false });
      if (!stat || !stat.isFile()) {
        sendJson(res, 400, { error: `입력을 찾을 수 없습니다: ${input}` });
        return;
      }
    }

    const outDir = path.dirname(resolvedOutput);
    if (!fs.existsSync(outDir)) {
      sendJson(res, 400, {
        error: `출력 폴더가 없습니다: ${outDir}`,
      });
      return;
    }

    if (fs.existsSync(resolvedOutput) && !body.overwrite) {
      sendJson(res, 409, {
        code: "exists",
        error: "출력 파일이 이미 있습니다.",
      });
      return;
    }

    const mode = ["auto", "copy", "reencode"].includes(body.mode)
      ? body.mode
      : "auto";
    const crfNumber = Number(body.crf);
    const crf = String(
      Number.isFinite(crfNumber)
        ? Math.min(51, Math.max(0, Math.round(crfNumber)))
        : 20
    );
    const preset = PRESETS.includes(body.preset) ? body.preset : "medium";

    let result;
    try {
      result = startJob({
        inputs,
        output: resolvedOutput,
        mode,
        crf,
        preset,
      });
    } catch (error) {
      sendJson(res, 400, { error: error.message });
      return;
    }

    sendJson(res, 202, { ok: true, reencoded: result.reencoded });
    return;
  }

  if (route === "POST /api/cancel") {
    if (job && job.running && job.child) {
      job.cancelled = true;
      job.child.kill("SIGKILL");
      sendJson(res, 200, { ok: true });
    } else {
      sendJson(res, 400, { error: "진행 중인 작업이 없습니다." });
    }
    return;
  }

  if (route === "POST /api/reveal") {
    const body = await readJson(req);
    const target =
      typeof body.path === "string" ? path.resolve(body.path) : "";
    if (!target || !fs.existsSync(target)) {
      sendJson(res, 404, { error: "파일이 없습니다." });
      return;
    }
    const child = spawn("explorer.exe", ["/select,", target], {
      detached: true,
      stdio: "ignore",
      windowsHide: true,
    });
    child.unref();
    sendJson(res, 200, { ok: true });
    return;
  }

  if (route === "GET /api/video") {
    const target = url.searchParams.get("path") || "";
    if (!target || !allowedFiles.has(canon(target))) {
      sendJson(res, 403, { error: "접근할 수 없는 파일입니다." });
      return;
    }
    serveVideo(req, res, path.resolve(target));
    return;
  }

  sendJson(res, 404, { error: "not found" });
}

function parseServerArgs(argv) {
  const options = { port: 3456, open: true };

  for (let i = 0; i < argv.length; i += 1) {
    const arg = argv[i];
    if (arg === "-h" || arg === "--help") {
      console.log(`Usage: node concat-videos-gui.js [options]

Options:
  --port <n>   Port to listen on (default: 3456)
  --no-open    Do not open the browser automatically
  -h, --help   Show this help`);
      process.exit(0);
    } else if (arg === "--port") {
      options.port = Number(argv[++i]);
    } else if (arg.startsWith("--port=")) {
      options.port = Number(arg.slice("--port=".length));
    } else if (arg === "--no-open") {
      options.open = false;
    } else {
      console.error(`Unknown option: ${arg}`);
      process.exit(1);
    }
  }

  if (!Number.isInteger(options.port) || options.port < 1 || options.port > 65535) {
    console.error("Invalid port.");
    process.exit(1);
  }

  return options;
}

function main() {
  const options = parseServerArgs(process.argv.slice(2));

  try {
    checkTools();
  } catch (error) {
    console.error(`Error: ${error.message}`);
    process.exit(1);
  }

  ensureUploadsDir();

  const server = http.createServer((req, res) => {
    handleRequest(req, res).catch((error) => {
      if (!res.headersSent) {
        sendJson(res, 500, { error: error.message });
      } else {
        res.end();
      }
    });
  });

  server.on("error", (error) => {
    console.error(`Server error: ${error.message}`);
    process.exit(1);
  });

  server.listen(options.port, "127.0.0.1", () => {
    const url = `http://127.0.0.1:${options.port}`;
    console.log(`Video concatenator GUI running at ${url}`);
    console.log("Press Ctrl+C to stop.");

    if (options.open) {
      const child = spawn("cmd.exe", ["/c", "start", "", url], {
        detached: true,
        stdio: "ignore",
        windowsHide: true,
      });
      child.unref();
    }
  });

  const shutdown = () => {
    if (job && job.child) {
      try {
        job.child.kill("SIGKILL");
      } catch {
        /* ignore */
      }
    }
    try {
      fs.rmSync(uploadsDir, { recursive: true, force: true });
    } catch {
      /* ignore */
    }
    process.exit(0);
  };

  process.on("SIGINT", shutdown);
  process.on("SIGTERM", shutdown);
}

main();
