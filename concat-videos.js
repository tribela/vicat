#!/usr/bin/env node
"use strict";

const { spawnSync } = require("child_process");
const fs = require("fs");
const os = require("os");
const path = require("path");

function usage() {
  console.log(`Usage: node concat-videos.js [options] <video...>

Concatenates video files in the given order using ffmpeg.

By default it stream-copies without re-encoding, and fails if the
inputs have incompatible codec parameters.

Options:
  -o, --output <file>  Output file (default: concat-<timestamp>.mp4)
      --copy           Force stream copy (default)
      --auto           Re-encode automatically when inputs are incompatible
      --reencode       Force re-encoding even if inputs are compatible
      --crf <n>        x264 quality for re-encoding (default: 20)
      --preset <name>  x264 preset for re-encoding (default: medium)
  -h, --help           Show this help

Examples:
  node concat-videos.js -o merged.mp4 a.mp4 b.mp4 c.mp4
  node concat-videos.js --reencode -o merged.mp4 *.mp4`);
}

function fail(message) {
  throw new Error(message);
}

function parseArgs(argv) {
  const options = {
    output: null,
    mode: "copy",
    crf: "20",
    preset: "medium",
    inputs: [],
  };

  for (let i = 0; i < argv.length; i += 1) {
    const arg = argv[i];
    switch (arg) {
      case "-h":
      case "--help":
        usage();
        process.exit(0);
        break;
      case "-o":
      case "--output":
        options.output = argv[++i];
        if (!options.output) fail(`${arg} requires a file path`);
        break;
      case "--copy":
        options.mode = "copy";
        break;
      case "--auto":
        options.mode = "auto";
        break;
      case "--reencode":
        options.mode = "reencode";
        break;
      case "--crf":
        options.crf = argv[++i];
        if (!options.crf) fail("--crf requires a value");
        break;
      case "--preset":
        options.preset = argv[++i];
        if (!options.preset) fail("--preset requires a value");
        break;
      default:
        if (arg.startsWith("-") && arg !== "-") {
          fail(`unknown option: ${arg}`);
        }
        options.inputs.push(arg);
    }
  }

  if (options.inputs.length < 2) {
    usage();
    fail("at least two input videos are required");
  }

  if (!options.output) {
    const stamp = new Date()
      .toISOString()
      .replace(/[-:]/g, "")
      .replace(/\..+$/, "");
    options.output = `concat-${stamp}.mp4`;
  }

  return options;
}

function checkTools() {
  for (const tool of ["ffmpeg", "ffprobe"]) {
    const result = spawnSync(tool, ["-version"], { encoding: "utf8" });
    if (result.error) {
      fail(`${tool} not found. Install ffmpeg and make sure it is on your PATH.`);
    }
  }
}

function probeVideo(file) {
  const result = spawnSync(
    "ffprobe",
    [
      "-v", "error",
      "-print_format", "json",
      "-show_streams",
      "-show_format",
      file,
    ],
    { encoding: "utf8" }
  );

  if (result.error) fail(`failed to run ffprobe: ${result.error.message}`);
  if (result.status !== 0) fail(`ffprobe could not read ${file}`);

  let data;
  try {
    data = JSON.parse(result.stdout);
  } catch {
    fail(`ffprobe returned invalid output for ${file}`);
  }

  const streams = data.streams || [];
  const video = streams.find(
    (s) => s.codec_type === "video" && s.disposition && s.disposition.attached_pic !== 1
  );
  if (!video) fail(`no video stream found in ${file}`);

  const audio = streams.find((s) => s.codec_type === "audio") || null;
  const duration = Number(
    (data.format && data.format.duration) ||
      video.duration ||
      (audio && audio.duration) ||
      0
  );

  return { file, video, audio, duration };
}

function signature(info) {
  const { video, audio } = info;
  return JSON.stringify({
    vcodec: video.codec_name,
    width: video.width,
    height: video.height,
    pix_fmt: video.pix_fmt,
    acodec: audio ? audio.codec_name : null,
    sample_rate: audio ? audio.sample_rate : null,
    channels: audio ? audio.channels : null,
  });
}

function isCompatible(probes) {
  return probes.every((p) => signature(p) === signature(probes[0]));
}

function describeMismatch(probes) {
  const fields = [
    ["vcodec", "video codec"],
    ["width", "width"],
    ["height", "height"],
    ["pix_fmt", "pixel format"],
    ["acodec", "audio codec"],
    ["sample_rate", "sample rate"],
    ["channels", "audio channels"],
  ];
  const differing = [];

  for (const [key, label] of fields) {
    const values = probes.map((p) => JSON.parse(signature(p))[key]);
    if (!values.every((v) => v === values[0])) {
      differing.push(`${label}: ${values.map((v) => v ?? "none").join(", ")}`);
    }
  }

  return differing.length ? differing.join("; ") : "";
}

function parseRate(rate, fallback) {
  if (!rate) return fallback;
  const [num, den] = rate.split("/").map(Number);
  if (!num || !den) return fallback;
  return num / den;
}

function formatRate(rate) {
  return String(Number(rate.toFixed(3)));
}

function escapeConcatPath(filePath) {
  return filePath.replace(/\\/g, "/").replace(/'/g, "'\\''");
}

function writeListFile(inputs, listPath) {
  const lines = ["ffconcat version 1.0"];
  for (const input of inputs) {
    lines.push(`file '${escapeConcatPath(path.resolve(input))}'`);
  }
  fs.writeFileSync(listPath, `${lines.join("\n")}\n`, "utf8");
}

function runFfmpeg(args) {
  console.log(`> ffmpeg ${args.join(" ")}`);
  const result = spawnSync("ffmpeg", args, { stdio: "inherit" });
  if (result.error) fail(`failed to start ffmpeg: ${result.error.message}`);
  return result.status === 0;
}

function copyArgs(options, listPath) {
  return [
    "-hide_banner", "-y",
    "-f", "concat", "-safe", "0", "-i", listPath,
    "-c", "copy",
    options.output,
  ];
}

function filterArgs(options, probes) {
  const hasAudio = probes.some((p) => p.audio);
  const width = Math.max(...probes.map((p) => p.video.width));
  const height = Math.max(...probes.map((p) => p.video.height));
  const evenWidth = width + (width % 2);
  const evenHeight = height + (height % 2);
  const fps = formatRate(
    Math.max(...probes.map((p) => parseRate(p.video.avg_frame_rate, 30)))
  );

  const chains = [];
  const concatInputs = [];

  probes.forEach((info, i) => {
    chains.push(
      `[${i}:v]fps=${fps},scale=${evenWidth}:${evenHeight}:force_original_aspect_ratio=decrease,` +
        `pad=${evenWidth}:${evenHeight}:(ow-iw)/2:(oh-ih)/2:color=black,setsar=1,` +
        `format=yuv420p[v${i}]`
    );
    concatInputs.push(`[v${i}]`);

    if (!hasAudio) return;

    if (info.audio) {
      chains.push(
        `[${i}:a]aresample=48000,aformat=sample_fmts=fltp:sample_rates=48000:` +
          `channel_layouts=stereo[a${i}]`
      );
    } else {
      if (!(info.duration > 0)) {
        fail(`cannot determine duration of ${info.file} (needed to pad missing audio)`);
      }
      chains.push(
        `anullsrc=r=48000:cl=stereo,atrim=duration=${info.duration}[a${i}]`
      );
    }
    concatInputs.push(`[a${i}]`);
  });

  chains.push(
    `${concatInputs.join("")}concat=n=${probes.length}:v=1:a=${hasAudio ? 1 : 0}` +
      `[vout]${hasAudio ? "[aout]" : ""}`
  );

  const args = ["-hide_banner", "-y"];
  for (const info of probes) args.push("-i", info.file);
  args.push("-filter_complex", chains.join(";"), "-map", "[vout]");
  if (hasAudio) args.push("-map", "[aout]");
  args.push(
    "-c:v", "libx264",
    "-preset", options.preset,
    "-crf", options.crf,
    "-pix_fmt", "yuv420p",
    "-c:a", "aac",
    "-b:a", "192k",
    "-movflags", "+faststart",
    options.output
  );
  return args;
}

function buildConcatCommand(options, probes) {
  const compatible = isCompatible(probes);

  if (options.mode === "copy" && !compatible) {
    throw new Error(
      `inputs are not stream-copy compatible (${describeMismatch(probes)})`
    );
  }

  const useCopy =
    options.mode === "copy" || (options.mode === "auto" && compatible);

  if (useCopy) {
    const listPath = path.join(
      os.tmpdir(),
      `concat-list-${process.pid}-${Date.now()}-${Math.random()
        .toString(36)
        .slice(2)}.txt`
    );
    writeListFile(options.inputs, listPath);
    return { args: copyArgs(options, listPath), listPath, reencoded: false };
  }

  return { args: filterArgs(options, probes), listPath: null, reencoded: true };
}

function validateInputs(inputs) {
  for (const input of inputs) {
    const stat = fs.statSync(input, { throwIfNoEntry: false });
    if (!stat || !stat.isFile()) fail(`input not found: ${input}`);
  }
}

function main() {
  const options = parseArgs(process.argv.slice(2));
  checkTools();
  validateInputs(options.inputs);

  const outPath = path.resolve(options.output);
  if (!fs.existsSync(path.dirname(outPath))) {
    fail(`output directory does not exist: ${path.dirname(outPath)}`);
  }

  const probes = options.inputs.map(probeVideo);

  if (options.mode === "auto" && !isCompatible(probes)) {
    console.log(
      `Inputs differ (${describeMismatch(probes)}); re-encoding with normalization.`
    );
  }

  const command = buildConcatCommand(options, probes);
  try {
    if (!runFfmpeg(command.args)) {
      fail("ffmpeg failed to concatenate the videos");
    }
  } finally {
    if (command.listPath) fs.rmSync(command.listPath, { force: true });
  }

  console.log(`\nDone: ${outPath}`);
}

if (require.main === module) {
  try {
    main();
  } catch (error) {
    console.error(`Error: ${error.message}`);
    process.exit(1);
  }
}

module.exports = {
  checkTools,
  probeVideo,
  signature,
  isCompatible,
  describeMismatch,
  parseRate,
  buildConcatCommand,
  validateInputs,
};
