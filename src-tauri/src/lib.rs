use std::collections::VecDeque;
use std::ffi::OsStr;
use std::fs::{self, File};
use std::io::{BufRead, BufReader, BufWriter, Read, Write};
use std::path::{Path, PathBuf};
use std::process::{Child, ChildStderr, ChildStdout, Command, Stdio};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Instant, SystemTime, UNIX_EPOCH};

use serde::{Deserialize, Serialize};
use serde_json::Value;
use tauri::{AppHandle, Manager, State};

#[cfg(windows)]
use std::os::windows::process::CommandExt;

#[cfg(windows)]
const CREATE_NO_WINDOW: u32 = 0x0800_0000;

#[cfg(windows)]
const FFMPEG_BIN: &str = "ffmpeg.exe";
#[cfg(not(windows))]
const FFMPEG_BIN: &str = "ffmpeg";

#[cfg(windows)]
const FFPROBE_BIN: &str = "ffprobe.exe";
#[cfg(not(windows))]
const FFPROBE_BIN: &str = "ffprobe";

const PRESETS: [&str; 9] = [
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

fn hidden_command(program: impl AsRef<OsStr>) -> Command {
    #[allow(unused_mut)]
    let mut command = Command::new(program);
    #[cfg(windows)]
    {
        command.creation_flags(CREATE_NO_WINDOW);
    }
    command
}

#[derive(Clone, Default)]
struct Tools {
    ffmpeg: Option<PathBuf>,
    ffprobe: Option<PathBuf>,
}

impl Tools {
    fn ready(&self) -> bool {
        self.ffmpeg.is_some() && self.ffprobe.is_some()
    }
}

#[derive(Serialize, Deserialize)]
struct ToolsConfig {
    ffmpeg: String,
    ffprobe: String,
}

#[derive(Default)]
struct DownloadState {
    running: bool,
    percent: f64,
    message: String,
    error: Option<String>,
}

#[cfg(windows)]
const FFMPEG_DOWNLOAD_URL: &str =
    "https://www.gyan.dev/ffmpeg/builds/ffmpeg-release-essentials.zip";

fn version_ok(program: &Path) -> bool {
    hidden_command(program)
        .arg("-version")
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .map(|status| status.success())
        .unwrap_or(false)
}

fn validate_tools(ffmpeg: &Path, ffprobe: &Path) -> Result<Tools, String> {
    if !version_ok(ffmpeg) {
        return Err("ffmpeg 실행 파일을 확인할 수 없습니다.".to_string());
    }
    if !version_ok(ffprobe) {
        return Err("ffprobe 실행 파일을 확인할 수 없습니다.".to_string());
    }
    Ok(Tools {
        ffmpeg: Some(ffmpeg.to_path_buf()),
        ffprobe: Some(ffprobe.to_path_buf()),
    })
}

fn find_in_path(name: &str) -> Option<PathBuf> {
    let path = PathBuf::from(name);
    if version_ok(&path) {
        Some(path)
    } else {
        None
    }
}

fn resolve_tools(config_path: Option<&Path>, app_data: &Path) -> Tools {
    if let Some(config_path) = config_path {
        if let Ok(bytes) = fs::read(config_path) {
            if let Ok(config) = serde_json::from_slice::<ToolsConfig>(&bytes) {
                if let Ok(tools) =
                    validate_tools(Path::new(&config.ffmpeg), Path::new(&config.ffprobe))
                {
                    return tools;
                }
            }
        }
    }

    let auto_ffmpeg = app_data.join("ffmpeg").join("bin").join(FFMPEG_BIN);
    let auto_ffprobe = app_data.join("ffmpeg").join("bin").join(FFPROBE_BIN);
    if let Ok(tools) = validate_tools(&auto_ffmpeg, &auto_ffprobe) {
        return tools;
    }

    if let (Some(ffmpeg), Some(ffprobe)) = (find_in_path("ffmpeg"), find_in_path("ffprobe")) {
        return Tools {
            ffmpeg: Some(ffmpeg),
            ffprobe: Some(ffprobe),
        };
    }

    Tools::default()
}

fn save_tools_config(config_path: &Path, tools: &Tools) -> Result<(), String> {
    let (Some(ffmpeg), Some(ffprobe)) = (&tools.ffmpeg, &tools.ffprobe) else {
        return Ok(());
    };

    if let Some(parent) = config_path.parent() {
        fs::create_dir_all(parent).map_err(|error| format!("설정 폴더 생성 실패: {error}"))?;
    }

    let config = ToolsConfig {
        ffmpeg: ffmpeg.to_string_lossy().into_owned(),
        ffprobe: ffprobe.to_string_lossy().into_owned(),
    };
    let bytes =
        serde_json::to_vec_pretty(&config).map_err(|error| format!("설정 직렬화 실패: {error}"))?;
    fs::write(config_path, bytes).map_err(|error| format!("설정 저장 실패: {error}"))
}

#[cfg(windows)]
fn set_download_progress(
    progress: &Arc<Mutex<DownloadState>>,
    percent: f64,
    message: impl Into<String>,
) {
    if let Ok(mut state) = progress.lock() {
        state.percent = percent.clamp(0.0, 100.0);
        state.message = message.into();
    }
}

#[cfg(windows)]
fn perform_download(
    progress: &Arc<Mutex<DownloadState>>,
    app_data: &Path,
) -> Result<Tools, String> {
    let temp_dir = std::env::temp_dir().join(format!(
        "video-concat-ffmpeg-{}",
        std::process::id()
    ));
    let _ = fs::remove_dir_all(&temp_dir);
    fs::create_dir_all(&temp_dir).map_err(|error| format!("임시 폴더 생성 실패: {error}"))?;
    let zip_path = temp_dir.join("ffmpeg.zip");

    let result = (|| -> Result<Tools, String> {
        set_download_progress(progress, 0.0, "다운로드 준비 중...");

        let response = ureq::get(FFMPEG_DOWNLOAD_URL)
            .call()
            .map_err(|error| format!("다운로드 실패: {error}"))?;
        let total = response
            .header("Content-Length")
            .and_then(|value| value.parse::<u64>().ok())
            .unwrap_or(0);

        let mut reader = response.into_reader();
        let mut writer = BufWriter::new(
            File::create(&zip_path).map_err(|error| format!("파일 생성 실패: {error}"))?,
        );
        let mut buffer = vec![0u8; 128 * 1024];
        let mut downloaded: u64 = 0;

        loop {
            let read = reader
                .read(&mut buffer)
                .map_err(|error| format!("다운로드 실패: {error}"))?;
            if read == 0 {
                break;
            }
            writer
                .write_all(&buffer[..read])
                .map_err(|error| format!("파일 저장 실패: {error}"))?;
            downloaded += read as u64;

            if total > 0 {
                let percent = downloaded as f64 / total as f64 * 100.0;
                set_download_progress(
                    progress,
                    percent,
                    format!("다운로드 중... {percent:.0}%"),
                );
            } else {
                set_download_progress(
                    progress,
                    0.0,
                    format!("다운로드 중... {} MB", downloaded / 1_048_576),
                );
            }
        }

        writer
            .flush()
            .map_err(|error| format!("파일 저장 실패: {error}"))?;
        drop(writer);

        set_download_progress(progress, 100.0, "압축 해제 중...");

        let destination_dir = app_data.join("ffmpeg").join("bin");
        fs::create_dir_all(&destination_dir)
            .map_err(|error| format!("대상 폴더 생성 실패: {error}"))?;

        let archive_file =
            File::open(&zip_path).map_err(|error| format!("압축 파일 열기 실패: {error}"))?;
        let mut archive = zip::ZipArchive::new(archive_file)
            .map_err(|error| format!("압축 파일 해석 실패: {error}"))?;

        let mut ffmpeg_path: Option<PathBuf> = None;
        let mut ffprobe_path: Option<PathBuf> = None;
        let mut license_saved = false;

        for index in 0..archive.len() {
            let mut entry = archive
                .by_index(index)
                .map_err(|error| format!("압축 항목 읽기 실패: {error}"))?;
            let name = entry
                .name()
                .map(|name| name.to_ascii_lowercase())
                .unwrap_or_default();
            let base_name = name.rsplit('/').next().unwrap_or(name.as_str());

            if !license_saved
                && (base_name == "license"
                    || base_name == "license.txt"
                    || base_name == "copying"
                    || base_name == "copying.txt")
            {
                let destination = app_data.join("ffmpeg").join("LICENSE.txt");
                let mut output = File::create(&destination)
                    .map_err(|error| format!("라이선스 저장 실패: {error}"))?;
                std::io::copy(&mut entry, &mut output)
                    .map_err(|error| format!("라이선스 추출 실패: {error}"))?;
                license_saved = true;
                continue;
            }

            let (file_name, slot) = if name.ends_with("ffmpeg.exe") {
                ("ffmpeg.exe", &mut ffmpeg_path)
            } else if name.ends_with("ffprobe.exe") {
                ("ffprobe.exe", &mut ffprobe_path)
            } else {
                continue;
            };

            let destination = destination_dir.join(file_name);
            let mut output = File::create(&destination)
                .map_err(|error| format!("실행 파일 저장 실패: {error}"))?;
            std::io::copy(&mut entry, &mut output)
                .map_err(|error| format!("압축 해제 실패: {error}"))?;
            *slot = Some(destination);
        }

        if !license_saved {
            let notice = "FFmpeg - https://ffmpeg.org/\n\
                          \n\
                          This build was downloaded from gyan.dev and is licensed under the\n\
                          GNU General Public License version 3 (GPLv3).\n\
                          License text: https://ffmpeg.org/legal.html\n\
                          Source code: https://ffmpeg.org/download.html\n";
            fs::write(app_data.join("ffmpeg").join("LICENSE.txt"), notice)
                .map_err(|error| format!("라이선스 고지 저장 실패: {error}"))?;
        }

        let source_notice = format!(
            "FFmpeg binaries were downloaded by VideoConcat.\n\n\
             Download URL: {FFMPEG_DOWNLOAD_URL}\n\
             License: GNU General Public License version 3 (GPLv3)\n\
             License text: https://ffmpeg.org/legal.html\n\
             Source code: https://ffmpeg.org/download.html\n"
        );
        fs::write(app_data.join("ffmpeg").join("SOURCE.txt"), source_notice)
            .map_err(|error| format!("출처 고지 저장 실패: {error}"))?;

        let ffmpeg = ffmpeg_path
            .ok_or_else(|| "압축 파일에서 ffmpeg.exe를 찾지 못했습니다.".to_string())?;
        let ffprobe = ffprobe_path
            .ok_or_else(|| "압축 파일에서 ffprobe.exe를 찾지 못했습니다.".to_string())?;
        validate_tools(&ffmpeg, &ffprobe)
    })();

    let _ = fs::remove_file(&zip_path);
    let _ = fs::remove_dir_all(&temp_dir);
    result
}

fn kill_pid(pid: u32) {
    #[cfg(windows)]
    {
        let _ = hidden_command("taskkill")
            .args(["/PID", &pid.to_string(), "/T", "/F"])
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status();
    }
    #[cfg(not(windows))]
    {
        let _ = hidden_command("kill")
            .args(["-9", &pid.to_string()])
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status();
    }
}

fn as_f64(value: &Value) -> f64 {
    value
        .as_f64()
        .or_else(|| value.as_str().and_then(|text| text.parse::<f64>().ok()))
        .unwrap_or(0.0)
}

fn as_u64(value: &Value) -> u64 {
    value
        .as_u64()
        .or_else(|| value.as_str().and_then(|text| text.parse::<u64>().ok()))
        .unwrap_or(0)
}

fn parse_rate(rate: &str) -> Option<f64> {
    let (numerator, denominator) = rate.split_once('/')?;
    let numerator: f64 = numerator.parse().ok()?;
    let denominator: f64 = denominator.parse().ok()?;
    if denominator == 0.0 || numerator <= 0.0 {
        return None;
    }
    Some(numerator / denominator)
}

fn format_rate(rate: f64) -> String {
    let text = format!("{rate:.3}");
    let trimmed = text.trim_end_matches('0').trim_end_matches('.');
    if trimmed.is_empty() {
        "30".to_string()
    } else {
        trimmed.to_string()
    }
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
struct VideoInfo {
    path: String,
    name: String,
    size: u64,
    duration: f64,
    width: u64,
    height: u64,
    vcodec: String,
    acodec: Option<String>,
    fps: Option<f64>,
}

#[derive(Debug, Clone, PartialEq)]
struct Signature {
    vcodec: String,
    width: u64,
    height: u64,
    pix_fmt: String,
    acodec: Option<String>,
    sample_rate: Option<u64>,
    channels: Option<u64>,
}

struct Probe {
    info: VideoInfo,
    signature: Signature,
    has_audio: bool,
}

fn probe_video(file_path: &Path, ffprobe: &Path) -> Result<Probe, String> {
    let output = hidden_command(ffprobe)
        .args([
            "-v",
            "error",
            "-print_format",
            "json",
            "-show_streams",
            "-show_format",
        ])
        .arg(file_path)
        .output()
        .map_err(|error| format!("ffprobe 실행 실패: {error}"))?;

    if !output.status.success() {
        return Err("파일을 읽을 수 없습니다.".to_string());
    }

    let data: Value = serde_json::from_slice(&output.stdout)
        .map_err(|error| format!("ffprobe 출력 해석 실패: {error}"))?;

    let empty = Vec::new();
    let streams = data["streams"].as_array().unwrap_or(&empty);

    let is_attached_pic = |stream: &&Value| {
        stream["disposition"]["attached_pic"].as_i64().unwrap_or(0) == 1
    };

    let video = streams
        .iter()
        .find(|stream| {
            stream["codec_type"].as_str() == Some("video") && !is_attached_pic(stream)
        })
        .ok_or_else(|| "영상 스트림이 없습니다.".to_string())?;

    let audio = streams
        .iter()
        .find(|stream| stream["codec_type"].as_str() == Some("audio"));

    let mut duration = as_f64(&data["format"]["duration"]);
    if duration <= 0.0 {
        duration = as_f64(&video["duration"]);
    }
    if duration <= 0.0 {
        if let Some(audio) = audio {
            duration = as_f64(&audio["duration"]);
        }
    }

    let fps = video["avg_frame_rate"]
        .as_str()
        .and_then(parse_rate)
        .or_else(|| video["r_frame_rate"].as_str().and_then(parse_rate));

    let vcodec = video["codec_name"]
        .as_str()
        .unwrap_or("unknown")
        .to_string();
    let pix_fmt = video["pix_fmt"].as_str().unwrap_or("").to_string();
    let width = as_u64(&video["width"]);
    let height = as_u64(&video["height"]);
    let acodec = audio.and_then(|stream| {
        stream["codec_name"].as_str().map(|codec| codec.to_string())
    });
    let sample_rate = audio.map(|stream| as_u64(&stream["sample_rate"]));
    let channels = audio.map(|stream| as_u64(&stream["channels"]));

    let metadata = fs::metadata(file_path)
        .map_err(|error| format!("파일 정보를 읽을 수 없습니다: {error}"))?;

    let name = file_path
        .file_name()
        .map(|name| name.to_string_lossy().into_owned())
        .unwrap_or_else(|| file_path.to_string_lossy().into_owned());

    let info = VideoInfo {
        path: file_path.to_string_lossy().into_owned(),
        name,
        size: metadata.len(),
        duration,
        width,
        height,
        vcodec: vcodec.clone(),
        acodec: acodec.clone(),
        fps: fps.map(|value| (value * 100.0).round() / 100.0),
    };

    let signature = Signature {
        vcodec,
        width,
        height,
        pix_fmt,
        acodec,
        sample_rate,
        channels,
    };

    Ok(Probe {
        info,
        signature,
        has_audio: audio.is_some(),
    })
}

fn is_compatible(probes: &[Probe]) -> bool {
    probes
        .windows(2)
        .all(|pair| pair[0].signature == pair[1].signature)
}

fn describe_mismatch(probes: &[Probe]) -> String {
    fn differ(name: &str, values: &[String], parts: &mut Vec<String>) {
        if values.iter().any(|value| value != &values[0]) {
            parts.push(format!("{name}: {}", values.join(", ")));
        }
    }

    let optional = |value: Option<String>| value.unwrap_or_else(|| "none".to_string());

    let mut parts = Vec::new();
    differ(
        "video codec",
        &probes
            .iter()
            .map(|probe| probe.signature.vcodec.clone())
            .collect::<Vec<_>>(),
        &mut parts,
    );
    differ(
        "width",
        &probes
            .iter()
            .map(|probe| probe.signature.width.to_string())
            .collect::<Vec<_>>(),
        &mut parts,
    );
    differ(
        "height",
        &probes
            .iter()
            .map(|probe| probe.signature.height.to_string())
            .collect::<Vec<_>>(),
        &mut parts,
    );
    differ(
        "pixel format",
        &probes
            .iter()
            .map(|probe| probe.signature.pix_fmt.clone())
            .collect::<Vec<_>>(),
        &mut parts,
    );
    differ(
        "audio codec",
        &probes
            .iter()
            .map(|probe| optional(probe.signature.acodec.clone()))
            .collect::<Vec<_>>(),
        &mut parts,
    );
    differ(
        "sample rate",
        &probes
            .iter()
            .map(|probe| {
                probe
                    .signature
                    .sample_rate
                    .map(|value| value.to_string())
                    .unwrap_or_else(|| "none".to_string())
            })
            .collect::<Vec<_>>(),
        &mut parts,
    );
    differ(
        "audio channels",
        &probes
            .iter()
            .map(|probe| {
                probe
                    .signature
                    .channels
                    .map(|value| value.to_string())
                    .unwrap_or_else(|| "none".to_string())
            })
            .collect::<Vec<_>>(),
        &mut parts,
    );

    if parts.is_empty() {
        "알 수 없는 차이".to_string()
    } else {
        parts.join("; ")
    }
}

fn write_list_file(inputs: &[ClipInput], list_path: &Path) -> Result<(), String> {
    let mut content = String::from("ffconcat version 1.0\n");
    for clip in inputs {
        let absolute =
            std::path::absolute(&clip.path).unwrap_or_else(|_| PathBuf::from(&clip.path));
        let escaped = absolute
            .to_string_lossy()
            .replace('\\', "/")
            .replace('\'', "'\\''");
        content.push_str(&format!("file '{escaped}'\n"));
        if let Some(start) = clip.trim_start {
            if start > 0.0 {
                content.push_str(&format!("inpoint {start:.6}\n"));
            }
        }
        if let Some(end) = clip.trim_end {
            if end > 0.0 {
                content.push_str(&format!("outpoint {end:.6}\n"));
            }
        }
    }
    fs::write(list_path, content).map_err(|error| format!("목록 파일을 쓸 수 없습니다: {error}"))
}

fn copy_args(list_path: &Path, output: &str) -> Vec<String> {
    vec![
        "-hide_banner".to_string(),
        "-y".to_string(),
        "-f".to_string(),
        "concat".to_string(),
        "-safe".to_string(),
        "0".to_string(),
        "-i".to_string(),
        list_path.to_string_lossy().into_owned(),
        "-c".to_string(),
        "copy".to_string(),
        output.to_string(),
    ]
}

fn parse_resolution(value: Option<&str>) -> Option<(u64, u64)> {
    let value = value?.trim();
    if value.is_empty() || value == "auto" {
        return None;
    }
    let (width, height) = value.split_once('x')?;
    let width: u64 = width.parse().ok()?;
    let height: u64 = height.parse().ok()?;
    if width < 16 || height < 16 || width > 16384 || height > 16384 {
        return None;
    }
    Some((width, height))
}

fn filter_args(
    inputs: &[ClipInput],
    probes: &[Probe],
    output: &str,
    crf: u32,
    preset: &str,
    resolution: Option<(u64, u64)>,
) -> Result<Vec<String>, String> {
    let has_audio = probes.iter().any(|probe| probe.has_audio);
    let auto_width = probes
        .iter()
        .map(|probe| probe.info.width)
        .max()
        .unwrap_or(0);
    let auto_height = probes
        .iter()
        .map(|probe| probe.info.height)
        .max()
        .unwrap_or(0);
    let (width, height) = resolution.unwrap_or((auto_width, auto_height));
    let even_width = width + width % 2;
    let even_height = height + height % 2;

    let mut fps = probes
        .iter()
        .filter_map(|probe| probe.info.fps)
        .fold(0.0_f64, f64::max);
    if fps <= 0.0 {
        fps = 30.0;
    }
    let fps_text = format_rate(fps);

    let mut chains = Vec::new();
    let mut concat_inputs = String::new();

    for (index, probe) in probes.iter().enumerate() {
        let clip = &inputs[index];
        let duration = probe.info.duration;
        let start = clip_start(clip, duration);
        let end = clip_end(clip, duration);
        let trimmed = clip.trim_start.is_some() || clip.trim_end.is_some();

        let mut video_filters = String::new();
        if trimmed {
            video_filters.push_str(&format!("trim=start={start:.6}"));
            if clip.trim_end.is_some() {
                video_filters.push_str(&format!(":end={end:.6}"));
            }
            video_filters.push_str(",setpts=PTS-STARTPTS,");
        }

        chains.push(format!(
            "[{index}:v]{video_filters}fps={fps_text},scale={even_width}:{even_height}:force_original_aspect_ratio=decrease,\
             pad={even_width}:{even_height}:(ow-iw)/2:(oh-ih)/2:color=black,setsar=1,format=yuv420p[v{index}]"
        ));
        concat_inputs.push_str(&format!("[v{index}]"));

        if !has_audio {
            continue;
        }

        if probe.has_audio {
            let mut audio_filters = String::new();
            if trimmed {
                audio_filters.push_str(&format!("atrim=start={start:.6}"));
                if clip.trim_end.is_some() {
                    audio_filters.push_str(&format!(":end={end:.6}"));
                }
                audio_filters.push_str(",asetpts=PTS-STARTPTS,");
            }

            chains.push(format!(
                "[{index}:a]{audio_filters}aresample=48000,aformat=sample_fmts=fltp:sample_rates=48000:\
                 channel_layouts=stereo[a{index}]"
            ));
        } else {
            let pad_duration = if trimmed {
                clip_length(clip, duration)
            } else {
                duration
            };
            if !(pad_duration > 0.0) {
                return Err(format!(
                    "{}의 길이를 알 수 없어 무음 오디오를 만들 수 없습니다.",
                    probe.info.name
                ));
            }
            chains.push(format!(
                "anullsrc=r=48000:cl=stereo,atrim=duration={pad_duration:.3}[a{index}]"
            ));
        }
        concat_inputs.push_str(&format!("[a{index}]"));
    }

    let maps: Vec<&str> = if has_audio {
        chains.push(format!(
            "{concat_inputs}concat=n={}:v=1:a=1[vout][aout]",
            probes.len()
        ));
        vec!["-map", "[vout]", "-map", "[aout]"]
    } else {
        chains.push(format!(
            "{concat_inputs}concat=n={}:v=1:a=0[vout]",
            probes.len()
        ));
        vec!["-map", "[vout]"]
    };

    let mut args: Vec<String> = vec!["-hide_banner".to_string(), "-y".to_string()];
    for clip in inputs {
        args.push("-i".to_string());
        args.push(clip.path.clone());
    }
    args.push("-filter_complex".to_string());
    args.push(chains.join(";"));
    for mapping in maps {
        args.push(mapping.to_string());
    }
    args.push("-c:v".to_string());
    args.push("libx264".to_string());
    args.push("-preset".to_string());
    args.push(preset.to_string());
    args.push("-crf".to_string());
    args.push(crf.to_string());
    args.push("-pix_fmt".to_string());
    args.push("yuv420p".to_string());
    args.push("-c:a".to_string());
    args.push("aac".to_string());
    args.push("-b:a".to_string());
    args.push("192k".to_string());
    args.push("-movflags".to_string());
    args.push("+faststart".to_string());
    args.push(output.to_string());

    Ok(args)
}

struct BuildResult {
    args: Vec<String>,
    list_path: Option<PathBuf>,
    reencoded: bool,
}

fn build_command(
    inputs: &[ClipInput],
    output: &str,
    mode: &str,
    crf: u32,
    preset: &str,
    probes: &[Probe],
    resolution: Option<(u64, u64)>,
) -> Result<BuildResult, String> {
    let compatible = is_compatible(probes);

    if mode == "copy" && !compatible {
        return Err(format!(
            "입력 영상의 포맷이 달라 복사할 수 없습니다 ({}).",
            describe_mismatch(probes)
        ));
    }

    let use_copy =
        mode == "copy" || (mode == "auto" && compatible && resolution.is_none());

    if use_copy {
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|duration| duration.as_nanos())
            .unwrap_or(0);
        let list_path = std::env::temp_dir().join(format!(
            "concat-list-{}-{nanos}.txt",
            std::process::id()
        ));
        write_list_file(inputs, &list_path)?;
        return Ok(BuildResult {
            args: copy_args(&list_path, output),
            list_path: Some(list_path),
            reencoded: false,
        });
    }

    Ok(BuildResult {
        args: filter_args(inputs, probes, output, crf, preset, resolution)?,
        list_path: None,
        reencoded: true,
    })
}

struct JobState {
    running: bool,
    cancelled: bool,
    percent: f64,
    out_time: f64,
    total_duration: f64,
    started_at: Option<Instant>,
    output: Option<String>,
    error: Option<String>,
    log: VecDeque<String>,
    reencoded: bool,
    pid: Option<u32>,
    list_path: Option<PathBuf>,
}

impl Default for JobState {
    fn default() -> Self {
        Self {
            running: false,
            cancelled: false,
            percent: 0.0,
            out_time: 0.0,
            total_duration: 0.0,
            started_at: None,
            output: None,
            error: None,
            log: VecDeque::new(),
            reencoded: false,
            pid: None,
            list_path: None,
        }
    }
}

struct AppState {
    job: Arc<Mutex<JobState>>,
    tools: Arc<Mutex<Tools>>,
    download: Arc<Mutex<DownloadState>>,
}

impl Default for AppState {
    fn default() -> Self {
        Self {
            job: Arc::new(Mutex::new(JobState::default())),
            tools: Arc::new(Mutex::new(Tools::default())),
            download: Arc::new(Mutex::new(DownloadState::default())),
        }
    }
}

fn update_percent(job: &mut JobState) {
    if job.total_duration > 0.0 {
        job.percent = ((job.out_time / job.total_duration) * 100.0).clamp(0.0, 99.9);
    }
}

fn spawn_progress_reader(stream: ChildStdout, job: Arc<Mutex<JobState>>) {
    thread::spawn(move || {
        let reader = BufReader::new(stream);
        for line in reader.lines().map_while(Result::ok) {
            let Some((key, value)) = line.split_once('=') else {
                continue;
            };
            if key == "out_time_us" || key == "out_time_ms" {
                if let Ok(microseconds) = value.trim().parse::<f64>() {
                    if let Ok(mut job) = job.lock() {
                        if !job.running {
                            break;
                        }
                        job.out_time = job.out_time.max(microseconds / 1_000_000.0);
                        update_percent(&mut job);
                    }
                }
            } else if key == "progress" && value.trim() == "end" {
                if let Ok(mut job) = job.lock() {
                    job.out_time = job.total_duration;
                }
            }
        }
    });
}

fn spawn_log_reader(stream: ChildStderr, job: Arc<Mutex<JobState>>) {
    thread::spawn(move || {
        let reader = BufReader::new(stream);
        for line in reader.lines().map_while(Result::ok) {
            if line.trim().is_empty() {
                continue;
            }
            if let Ok(mut job) = job.lock() {
                job.log.push_back(line);
                while job.log.len() > 100 {
                    job.log.pop_front();
                }
            }
        }
    });
}

fn spawn_waiter(mut child: Child, job: Arc<Mutex<JobState>>, output: String) {
    thread::spawn(move || {
        let status = child.wait();

        if let Ok(mut job) = job.lock() {
            job.running = false;
            job.pid = None;

            if let Some(list_path) = job.list_path.take() {
                let _ = fs::remove_file(list_path);
            }

            let success = status.as_ref().map(|status| status.success()).unwrap_or(false);

            if success && !job.cancelled {
                job.percent = 100.0;
                job.output = Some(output);
                job.error = None;
            } else {
                job.output = None;
                job.error = Some(if job.cancelled {
                    "사용자가 작업을 취소했습니다.".to_string()
                } else {
                    match &status {
                        Ok(status) => format!(
                            "ffmpeg가 비정상 종료되었습니다 (코드 {}).",
                            status
                                .code()
                                .map(|code| code.to_string())
                                .unwrap_or_else(|| "?".to_string())
                        ),
                        Err(error) => format!("ffmpeg 종료 상태를 읽을 수 없습니다: {error}"),
                    }
                });
                let _ = fs::remove_file(Path::new(&output));
            }
        }
    });
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct ProbeResponse {
    items: Vec<VideoInfo>,
    errors: Vec<String>,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase")]
struct ClipInput {
    path: String,
    #[serde(default)]
    trim_start: Option<f64>,
    #[serde(default)]
    trim_end: Option<f64>,
}

fn clip_start(clip: &ClipInput, duration: f64) -> f64 {
    if !(duration > 0.0) {
        return 0.0;
    }
    clip.trim_start.unwrap_or(0.0).clamp(0.0, duration)
}

fn clip_end(clip: &ClipInput, duration: f64) -> f64 {
    if !(duration > 0.0) {
        return 0.0;
    }
    let start = clip_start(clip, duration);
    clip.trim_end.unwrap_or(duration).clamp(start, duration)
}

fn clip_length(clip: &ClipInput, duration: f64) -> f64 {
    (clip_end(clip, duration) - clip_start(clip, duration)).max(0.0)
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct StartOptions {
    inputs: Vec<ClipInput>,
    output: String,
    mode: String,
    #[serde(default)]
    resolution: Option<String>,
    crf: u32,
    preset: String,
    overwrite: bool,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct StartResponse {
    reencoded: bool,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct Status {
    idle: bool,
    running: bool,
    percent: f64,
    output: Option<String>,
    error: Option<String>,
    log: String,
    reencoded: bool,
    elapsed: u64,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct ToolStatus {
    ready: bool,
    ffmpeg: Option<String>,
    ffprobe: Option<String>,
    auto_download: bool,
    downloading: bool,
    download_percent: f64,
    download_message: String,
    download_error: Option<String>,
}

fn build_tool_status(state: &AppState) -> ToolStatus {
    let tools = state
        .tools
        .lock()
        .map(|tools| tools.clone())
        .unwrap_or_default();
    let (downloading, download_percent, download_message, download_error) =
        match state.download.lock() {
            Ok(download) => (
                download.running,
                (download.percent * 10.0).round() / 10.0,
                download.message.clone(),
                download.error.clone(),
            ),
            Err(_) => (
                false,
                0.0,
                String::new(),
                Some("다운로드 상태를 읽을 수 없습니다.".to_string()),
            ),
        };

    ToolStatus {
        ready: tools.ready(),
        ffmpeg: tools
            .ffmpeg
            .map(|path| path.to_string_lossy().into_owned()),
        ffprobe: tools
            .ffprobe
            .map(|path| path.to_string_lossy().into_owned()),
        auto_download: cfg!(windows),
        downloading,
        download_percent,
        download_message,
        download_error,
    }
}

#[tauri::command]
fn tool_status(state: State<'_, AppState>) -> ToolStatus {
    build_tool_status(&state)
}

#[cfg(windows)]
#[tauri::command]
fn download_ffmpeg(app: AppHandle, state: State<'_, AppState>) -> Result<(), String> {
    {
        let download = state
            .download
            .lock()
            .map_err(|_| "상태 잠금 실패".to_string())?;
        if download.running {
            return Err("이미 다운로드 중입니다.".to_string());
        }
    }

    let app_data = app
        .path()
        .app_data_dir()
        .map_err(|error| format!("앱 데이터 폴더를 찾을 수 없습니다: {error}"))?;
    let config_path = app
        .path()
        .app_config_dir()
        .ok()
        .map(|directory| directory.join("tools.json"));

    let tools_handle = state.tools.clone();
    let download_handle = state.download.clone();

    {
        let mut download = download_handle
            .lock()
            .map_err(|_| "상태 잠금 실패".to_string())?;
        *download = DownloadState {
            running: true,
            percent: 0.0,
            message: "다운로드 준비 중...".to_string(),
            error: None,
        };
    }

    thread::spawn(move || {
        let result = perform_download(&download_handle, &app_data);

        match result {
            Ok(tools) => {
                if let Some(config_path) = config_path.as_deref() {
                    let _ = save_tools_config(config_path, &tools);
                }
                if let Ok(mut tools_state) = tools_handle.lock() {
                    *tools_state = tools;
                }
                if let Ok(mut download) = download_handle.lock() {
                    download.running = false;
                    download.percent = 100.0;
                    download.message = "다운로드 완료".to_string();
                    download.error = None;
                }
            }
            Err(error) => {
                if let Ok(mut download) = download_handle.lock() {
                    download.running = false;
                    download.message = String::new();
                    download.error = Some(error);
                }
            }
        }
    });

    Ok(())
}

#[cfg(not(windows))]
#[tauri::command]
fn download_ffmpeg(_app: AppHandle, _state: State<'_, AppState>) -> Result<(), String> {
    Err(
        "자동 다운로드는 Windows에서만 지원됩니다. ffmpeg를 PATH에 설치하거나 실행 파일을 직접 선택하세요."
            .to_string(),
    )
}

#[tauri::command]
fn open_url(url: String) -> Result<(), String> {
    if !url.starts_with("https://ffmpeg.org/")
        && !url.starts_with("https://www.gyan.dev/")
    {
        return Err("허용되지 않은 주소입니다.".to_string());
    }

    #[cfg(windows)]
    {
        hidden_command("cmd.exe")
            .args(["/c", "start", "", &url])
            .spawn()
            .map_err(|error| format!("브라우저를 열 수 없습니다: {error}"))?;
    }

    #[cfg(not(windows))]
    {
        hidden_command("xdg-open")
            .arg(&url)
            .spawn()
            .map_err(|error| format!("브라우저를 열 수 없습니다: {error}"))?;
    }

    Ok(())
}

#[tauri::command]
fn pick_ffmpeg(app: AppHandle, state: State<'_, AppState>) -> Result<Option<ToolStatus>, String> {
    let mut dialog = rfd::FileDialog::new().set_title("ffmpeg 실행 파일 선택");

    #[cfg(windows)]
    {
        dialog = dialog.add_filter("ffmpeg", &["exe"]);
    }
    #[cfg(not(windows))]
    {
        dialog = dialog.add_filter("All files", &["*"]);
    }

    let Some(ffmpeg) = dialog.pick_file() else {
        return Ok(None);
    };

    let ffprobe = {
        let candidate = ffmpeg.with_file_name(FFPROBE_BIN);
        if candidate.exists() {
            candidate
        } else {
            find_in_path(FFPROBE_BIN).unwrap_or(candidate)
        }
    };
    let tools = validate_tools(&ffmpeg, &ffprobe)?;

    if let Ok(config_directory) = app.path().app_config_dir() {
        let _ = save_tools_config(&config_directory.join("tools.json"), &tools);
    }

    *state
        .tools
        .lock()
        .map_err(|_| "상태 잠금 실패".to_string())? = tools;

    Ok(Some(build_tool_status(&state)))
}

#[tauri::command]
fn probe(paths: Vec<String>, state: State<'_, AppState>) -> ProbeResponse {
    let ffprobe = match state.tools.lock() {
        Ok(tools) => tools.ffprobe.clone(),
        Err(_) => None,
    };
    let Some(ffprobe) = ffprobe else {
        return ProbeResponse {
            items: Vec::new(),
            errors: vec![
                "ffmpeg가 준비되지 않았습니다. 먼저 다운로드하거나 경로를 지정하세요."
                    .to_string(),
            ],
        };
    };

    let mut items = Vec::new();
    let mut errors = Vec::new();

    for path in paths {
        match probe_video(Path::new(&path), &ffprobe) {
            Ok(probe) => items.push(probe.info),
            Err(error) => {
                let name = Path::new(&path)
                    .file_name()
                    .map(|name| name.to_string_lossy().into_owned())
                    .unwrap_or_else(|| path.clone());
                errors.push(format!("{name}: {error}"));
            }
        }
    }

    ProbeResponse { items, errors }
}

#[tauri::command]
fn pick_files() -> Vec<String> {
    rfd::FileDialog::new()
        .add_filter(
            "Video files",
            &[
                "mp4", "mov", "mkv", "avi", "webm", "m4v", "ts", "flv", "wmv", "mpg", "mpeg",
            ],
        )
        .add_filter("All files", &["*"])
        .pick_files()
        .unwrap_or_default()
        .into_iter()
        .map(|path| path.to_string_lossy().into_owned())
        .collect()
}

#[tauri::command]
fn save_file(suggested: Option<String>) -> Option<String> {
    let mut dialog = rfd::FileDialog::new()
        .add_filter("MP4 video", &["mp4"])
        .add_filter("All files", &["*"]);

    match suggested.filter(|value| !value.trim().is_empty()) {
        Some(suggested) => {
            let path = PathBuf::from(&suggested);
            if let Some(name) = path.file_name().and_then(|name| name.to_str()) {
                dialog = dialog.set_file_name(name);
            }
            if let Some(directory) = path.parent() {
                if directory.exists() {
                    dialog = dialog.set_directory(directory);
                }
            }
        }
        None => {
            dialog = dialog.set_file_name("merged.mp4");
        }
    }

    dialog
        .save_file()
        .map(|path| path.to_string_lossy().into_owned())
}

#[tauri::command]
fn output_exists(path: String) -> bool {
    Path::new(&path).exists()
}

#[tauri::command]
fn start_concat(options: StartOptions, state: State<'_, AppState>) -> Result<StartResponse, String> {
    {
        let job = state.job.lock().map_err(|_| "상태 잠금 실패".to_string())?;
        if job.running {
            return Err("이미 작업이 진행 중입니다.".to_string());
        }
    }

    let StartOptions {
        mut inputs,
        output,
        mode,
        resolution,
        crf,
        preset,
        overwrite,
    } = options;

    if inputs.is_empty() {
        return Err("영상을 1개 이상 선택하세요.".to_string());
    }
    if output.trim().is_empty() {
        return Err("출력 파일 경로를 입력하세요.".to_string());
    }

    let mode = match mode.as_str() {
        "auto" => "auto",
        "reencode" => "reencode",
        _ => "copy",
    };
    let preset = if PRESETS.contains(&preset.as_str()) {
        preset.as_str()
    } else {
        "medium"
    };
    let crf = crf.min(51);

    let output_path = PathBuf::from(&output);
    let output_directory = output_path
        .parent()
        .ok_or_else(|| "출력 경로가 올바르지 않습니다.".to_string())?;
    if !output_directory.exists() {
        return Err(format!(
            "출력 폴더가 없습니다: {}",
            output_directory.display()
        ));
    }
    if output_path.exists() && !overwrite {
        return Err("EXISTS:출력 파일이 이미 있습니다.".to_string());
    }

    let absolute_output =
        std::path::absolute(&output_path).unwrap_or_else(|_| output_path.clone());
    let normalized_output = absolute_output.to_string_lossy().to_lowercase();

    for clip in &inputs {
        let input = &clip.path;
        let metadata =
            fs::metadata(input).map_err(|_| format!("입력을 찾을 수 없습니다: {input}"))?;
        if !metadata.is_file() {
            return Err(format!("입력이 파일이 아닙니다: {input}"));
        }
        let absolute_input =
            std::path::absolute(input).unwrap_or_else(|_| PathBuf::from(input));
        if absolute_input.to_string_lossy().to_lowercase() == normalized_output {
            return Err("출력 파일은 입력 영상과 다른 경로여야 합니다.".to_string());
        }
    }

    let (ffmpeg, ffprobe) = {
        let tools = state
            .tools
            .lock()
            .map_err(|_| "상태 잠금 실패".to_string())?;
        match (&tools.ffmpeg, &tools.ffprobe) {
            (Some(ffmpeg), Some(ffprobe)) => (ffmpeg.clone(), ffprobe.clone()),
            _ => {
                return Err(
                    "ffmpeg가 준비되지 않았습니다. 먼저 다운로드하거나 경로를 지정하세요."
                        .to_string(),
                )
            }
        }
    };

    let probes = inputs
        .iter()
        .map(|clip| probe_video(Path::new(&clip.path), &ffprobe))
        .collect::<Result<Vec<_>, _>>()?;

    for (clip, probe) in inputs.iter_mut().zip(probes.iter()) {
        if !(probe.info.duration > 0.0) {
            if clip.trim_start.is_some() || clip.trim_end.is_some() {
                return Err(format!(
                    "{}: 영상 길이를 알 수 없어 자를 수 없습니다.",
                    probe.info.name
                ));
            }
            continue;
        }

        let start = clip_start(clip, probe.info.duration);
        let end = clip_end(clip, probe.info.duration);
        if end - start < 0.05 {
            return Err(format!("{}: 자른 구간이 너무 짧습니다.", probe.info.name));
        }

        clip.trim_start = if start > 0.01 { Some(start) } else { None };
        clip.trim_end = if end < probe.info.duration - 0.01 {
            Some(end)
        } else {
            None
        };
    }

    let total_duration = probes
        .iter()
        .enumerate()
        .map(|(index, probe)| clip_length(&inputs[index], probe.info.duration))
        .sum();
    let target_resolution = parse_resolution(resolution.as_deref());
    let build = build_command(
        &inputs,
        &output,
        mode,
        crf,
        preset,
        &probes,
        target_resolution,
    )?;

    let mut args = build.args;
    let insert_at = args
        .iter()
        .position(|argument| argument == "-hide_banner")
        .map(|index| index + 1)
        .unwrap_or(0);
    args.splice(
        insert_at..insert_at,
        [
            "-progress".to_string(),
            "pipe:1".to_string(),
            "-nostats".to_string(),
        ],
    );

    let mut child = hidden_command(&ffmpeg)
        .args(&args)
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .map_err(|error| format!("ffmpeg 실행 실패: {error}"))?;

    let stdout = child.stdout.take();
    let stderr = child.stderr.take();
    let pid = child.id();
    let job_handle = state.job.clone();

    {
        let mut job = job_handle
            .lock()
            .map_err(|_| "상태 잠금 실패".to_string())?;
        *job = JobState {
            running: true,
            cancelled: false,
            percent: 0.0,
            out_time: 0.0,
            total_duration,
            started_at: Some(Instant::now()),
            output: None,
            error: None,
            log: VecDeque::new(),
            reencoded: build.reencoded,
            pid: Some(pid),
            list_path: build.list_path,
        };
    }

    if let Some(stdout) = stdout {
        spawn_progress_reader(stdout, job_handle.clone());
    }
    if let Some(stderr) = stderr {
        spawn_log_reader(stderr, job_handle.clone());
    }

    let reencoded = build.reencoded;
    spawn_waiter(child, job_handle, output);

    Ok(StartResponse { reencoded })
}

#[tauri::command]
fn status(state: State<'_, AppState>) -> Status {
    let job = match state.job.lock() {
        Ok(job) => job,
        Err(_) => {
            return Status {
                idle: false,
                running: false,
                percent: 0.0,
                output: None,
                error: Some("상태를 읽을 수 없습니다.".to_string()),
                log: String::new(),
                reencoded: false,
                elapsed: 0,
            };
        }
    };

    let idle = !job.running && job.output.is_none() && job.error.is_none();
    let elapsed = job
        .started_at
        .map(|started| started.elapsed().as_secs())
        .unwrap_or(0);

    Status {
        idle,
        running: job.running,
        percent: (job.percent * 10.0).round() / 10.0,
        output: job.output.clone(),
        error: job.error.clone(),
        log: job.log.iter().cloned().collect::<Vec<_>>().join("\n"),
        reencoded: job.reencoded,
        elapsed,
    }
}

#[tauri::command]
fn cancel(state: State<'_, AppState>) -> Result<(), String> {
    let pid = {
        let mut job = state.job.lock().map_err(|_| "상태 잠금 실패".to_string())?;
        if !job.running {
            return Err("진행 중인 작업이 없습니다.".to_string());
        }
        job.cancelled = true;
        job.pid
    };

    if let Some(pid) = pid {
        kill_pid(pid);
    }

    Ok(())
}

#[tauri::command]
fn reveal(path: String) -> Result<(), String> {
    let target = PathBuf::from(&path);
    if !target.exists() {
        return Err("파일이 없습니다.".to_string());
    }

    #[cfg(windows)]
    {
        hidden_command("explorer.exe")
            .arg("/select,")
            .arg(&target)
            .spawn()
            .map_err(|error| format!("탐색기를 열 수 없습니다: {error}"))?;
    }

    #[cfg(not(windows))]
    {
        let directory = target.parent().unwrap_or_else(|| Path::new("."));
        hidden_command("xdg-open")
            .arg(directory)
            .spawn()
            .map_err(|error| format!("파일 관리자를 열 수 없습니다: {error}"))?;
    }

    Ok(())
}

pub fn run() {
    tauri::Builder::default()
        .manage(AppState::default())
        .setup(|app| {
            let config_path = app
                .path()
                .app_config_dir()
                .ok()
                .map(|directory| directory.join("tools.json"));
            let app_data = app
                .path()
                .app_data_dir()
                .unwrap_or_else(|_| std::env::temp_dir());
            let tools = resolve_tools(config_path.as_deref(), &app_data);

            if let Ok(mut state) = app.state::<AppState>().tools.lock() {
                *state = tools;
            }

            Ok(())
        })
        .invoke_handler(tauri::generate_handler![
            tool_status,
            download_ffmpeg,
            pick_ffmpeg,
            open_url,
            probe,
            pick_files,
            save_file,
            output_exists,
            start_concat,
            status,
            cancel,
            reveal
        ])
        .on_window_event(|window, event| {
            if matches!(event, tauri::WindowEvent::CloseRequested { .. }) {
                if let Ok(job) = window.state::<AppState>().job.lock() {
                    if job.running {
                        if let Some(pid) = job.pid {
                            kill_pid(pid);
                        }
                    }
                }
            }
        })
        .run(tauri::generate_context!())
        .expect("error while running tauri application");
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::{SystemTime, UNIX_EPOCH};

    fn test_dir(label: &str) -> PathBuf {
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let dir = std::env::temp_dir().join(format!("video-concat-test-{label}-{nanos}"));
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    fn run_ffmpeg(args: &[String]) -> bool {
        hidden_command("ffmpeg")
            .args(args)
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status()
            .map(|status| status.success())
            .unwrap_or(false)
    }

    fn make_video(dir: &Path, name: &str, size: &str, with_audio: bool, duration: f64) -> String {
        let path = dir.join(name);
        let mut args: Vec<String> = vec![
            "-hide_banner".to_string(),
            "-loglevel".to_string(),
            "error".to_string(),
            "-y".to_string(),
            "-f".to_string(),
            "lavfi".to_string(),
            "-i".to_string(),
            format!("testsrc=size={size}:rate=30:duration={duration}"),
        ];

        if with_audio {
            args.push("-f".to_string());
            args.push("lavfi".to_string());
            args.push("-i".to_string());
            args.push(format!("sine=frequency=440:duration={duration}"));
        }

        args.push("-c:v".to_string());
        args.push("libx264".to_string());
        args.push("-pix_fmt".to_string());
        args.push("yuv420p".to_string());

        if with_audio {
            args.push("-c:a".to_string());
            args.push("aac".to_string());
        }

        args.push(path.to_string_lossy().into_owned());
        assert!(run_ffmpeg(&args), "failed to create test video {name}");
        path.to_string_lossy().into_owned()
    }

    fn full_clip(path: String) -> ClipInput {
        ClipInput {
            path,
            trim_start: None,
            trim_end: None,
        }
    }

    fn trimmed_clip(path: String, start: f64, end: f64) -> ClipInput {
        ClipInput {
            path,
            trim_start: Some(start),
            trim_end: Some(end),
        }
    }

    #[test]
    fn copy_mode_concatenates_compatible_videos() {
        let dir = test_dir("copy");
        let a = make_video(&dir, "a.mp4", "320x240", true, 2.0);
        let b = make_video(&dir, "b.mp4", "320x240", true, 2.0);
        let output = dir.join("out.mp4").to_string_lossy().into_owned();

        let probes = vec![
            probe_video(Path::new(&a), Path::new("ffprobe")).unwrap(),
            probe_video(Path::new(&b), Path::new("ffprobe")).unwrap(),
        ];
        assert!(is_compatible(&probes));

        let build = build_command(
            &[full_clip(a.clone()), full_clip(b.clone())],
            &output,
            "auto",
            20,
            "medium",
            &probes,
            None,
        )
        .unwrap();
        assert!(!build.reencoded);

        let BuildResult {
            args, list_path, ..
        } = build;
        assert!(run_ffmpeg(&args));

        let result = probe_video(Path::new(&output), Path::new("ffprobe")).unwrap();
        assert!(
            (result.info.duration - 4.0).abs() < 0.5,
            "unexpected duration {}",
            result.info.duration
        );

        if let Some(list_path) = list_path {
            let _ = fs::remove_file(list_path);
        }
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn auto_mode_normalizes_mixed_inputs() {
        let dir = test_dir("filter");
        let a = make_video(&dir, "a.mp4", "320x240", true, 2.0);
        let b = make_video(&dir, "b.mp4", "640x360", false, 2.0);
        let output = dir.join("out.mp4").to_string_lossy().into_owned();

        let probes = vec![
            probe_video(Path::new(&a), Path::new("ffprobe")).unwrap(),
            probe_video(Path::new(&b), Path::new("ffprobe")).unwrap(),
        ];
        assert!(!is_compatible(&probes));

        let build = build_command(
            &[full_clip(a.clone()), full_clip(b.clone())],
            &output,
            "auto",
            20,
            "medium",
            &probes,
            None,
        )
        .unwrap();
        assert!(build.reencoded);
        assert!(build
            .args
            .iter()
            .any(|argument| argument.contains("anullsrc")));
        assert!(run_ffmpeg(&build.args));

        let result = probe_video(Path::new(&output), Path::new("ffprobe")).unwrap();
        assert_eq!(result.info.width, 640);
        assert_eq!(result.info.height, 360);
        assert!(result.has_audio);
        assert!(
            result.info.duration > 3.5 && result.info.duration < 4.6,
            "unexpected duration {}",
            result.info.duration
        );

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn reencode_trims_single_video() {
        let dir = test_dir("trim-single");
        let source = make_video(&dir, "source.mp4", "320x240", true, 4.0);
        let output = dir.join("out.mp4").to_string_lossy().into_owned();

        let probes = vec![probe_video(Path::new(&source), Path::new("ffprobe")).unwrap()];
        let inputs = vec![trimmed_clip(source.clone(), 1.0, 3.0)];

        let build = build_command(
            &inputs,
            &output,
            "reencode",
            20,
            "medium",
            &probes,
            Some((640, 360)),
        )
        .unwrap();
        assert!(build.reencoded);
        assert!(run_ffmpeg(&build.args));

        let result = probe_video(Path::new(&output), Path::new("ffprobe")).unwrap();
        assert!(
            (result.info.duration - 2.0).abs() < 0.15,
            "unexpected duration {}",
            result.info.duration
        );
        assert_eq!(result.info.width, 640);
        assert_eq!(result.info.height, 360);
        assert!(result.has_audio);

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn copy_trim_writes_list_points() {
        let dir = test_dir("trim-copy");
        let source = make_video(&dir, "source.mp4", "320x240", true, 4.0);
        let output = dir.join("out.mp4").to_string_lossy().into_owned();

        let probes = vec![probe_video(Path::new(&source), Path::new("ffprobe")).unwrap()];
        let inputs = vec![trimmed_clip(source.clone(), 1.0, 3.0)];

        let build = build_command(&inputs, &output, "copy", 20, "medium", &probes, None).unwrap();
        assert!(!build.reencoded);

        let list_path = build.list_path.unwrap();
        let content = fs::read_to_string(&list_path).unwrap();
        assert!(content.contains("inpoint 1.000000"));
        assert!(content.contains("outpoint 3.000000"));

        let _ = fs::remove_file(list_path);
        let _ = fs::remove_dir_all(&dir);
    }

    #[cfg(windows)]
    #[test]
    #[ignore = "downloads ffmpeg from the network"]
    fn downloads_ffmpeg_bundle() {
        let dir = test_dir("download");
        let progress = Arc::new(Mutex::new(DownloadState::default()));

        let tools = perform_download(&progress, &dir).unwrap();
        assert!(tools.ready());
        assert!(tools.ffmpeg.as_ref().unwrap().exists());
        assert!(tools.ffprobe.as_ref().unwrap().exists());
        assert!(dir.join("ffmpeg").join("LICENSE.txt").exists());
        assert!(dir.join("ffmpeg").join("SOURCE.txt").exists());

        let _ = fs::remove_dir_all(&dir);
    }
}
