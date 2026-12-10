//! "Ask Claude": send a captured window to Claude and return the text answer.
//! Opt-in only (`Config::ai_enabled`). Two backends: the Anthropic API, or the Claude Code CLI.

use crate::config::{AiBackend, Config};
use crate::secret;
use base64::Engine;
use image::RgbaImage;
use std::io::Read;
use std::os::windows::process::CommandExt;
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

const MAX_SIDE: u32 = 1568; // larger images are downscaled by the API anyway; this saves upload time

pub fn ask(cfg: &Config, img: &RgbaImage) -> Result<String, String> {
    let jpeg = encode_jpeg(img)?;
    match cfg.ai_backend {
        AiBackend::Api => ask_api(cfg, &jpeg),
        AiBackend::ClaudeCli => ask_cli(cfg, &jpeg),
    }
}

/// The user's prompt, plus a nudge that Markdown is rendered (compactly) when that setting is on.
fn full_prompt(cfg: &Config) -> String {
    if cfg.ai_markdown {
        format!(
            "{} You may format with Markdown (bold, italics, short headings, bullet lists, `inline code`, code blocks); it is rendered in a small notification, so keep it compact.",
            cfg.ai_prompt
        )
    } else {
        cfg.ai_prompt.clone()
    }
}

fn encode_jpeg(img: &RgbaImage) -> Result<Vec<u8>, String> {
    let rgb = image::DynamicImage::ImageRgba8(img.clone()).to_rgb8();
    let (w, h) = rgb.dimensions();
    let rgb = if w.max(h) > MAX_SIDE {
        let s = MAX_SIDE as f32 / w.max(h) as f32;
        image::imageops::resize(&rgb, ((w as f32 * s) as u32).max(1), ((h as f32 * s) as u32).max(1), image::imageops::FilterType::Triangle)
    } else {
        rgb
    };
    let mut out = Vec::new();
    image::codecs::jpeg::JpegEncoder::new_with_quality(&mut out, 85)
        .encode_image(&rgb)
        .map_err(|e| format!("could not encode image: {e}"))?;
    Ok(out)
}

fn ask_api(cfg: &Config, jpeg: &[u8]) -> Result<String, String> {
    let key = secret::get_api_key().ok_or("No API key saved - add one in Settings > Ask Claude")?;
    let body = serde_json::json!({
        "model": cfg.ai_model,
        "max_tokens": cfg.ai_max_tokens,
        "system": SYSTEM_PROMPT,
        "messages": [{
            "role": "user",
            "content": [
                { "type": "image", "source": {
                    "type": "base64", "media_type": "image/jpeg",
                    "data": base64::engine::general_purpose::STANDARD.encode(jpeg) } },
                { "type": "text", "text": full_prompt(cfg) }
            ]
        }]
    });
    let agent = ureq::AgentBuilder::new().timeout(Duration::from_secs(45)).build();
    let resp = agent
        .post("https://api.anthropic.com/v1/messages")
        .set("x-api-key", &key)
        .set("anthropic-version", "2023-06-01")
        .send_json(body);
    match resp {
        Ok(r) => {
            let v: serde_json::Value = r.into_json().map_err(|e| format!("bad response: {e}"))?;
            let text: String = v["content"]
                .as_array()
                .map(|a| a.iter().filter_map(|b| b["text"].as_str()).collect::<Vec<_>>().join("\n"))
                .unwrap_or_default();
            if text.trim().is_empty() {
                Err("Claude returned no text".into())
            } else {
                Ok(text.trim().to_string())
            }
        }
        Err(ureq::Error::Status(code, r)) => {
            let msg = r
                .into_json::<serde_json::Value>()
                .ok()
                .and_then(|v| v["error"]["message"].as_str().map(str::to_string))
                .unwrap_or_default();
            Err(match code {
                401 => "API key rejected (401) - check the key in Settings".into(),
                402 | 403 => format!("Not allowed ({code}): {msg}"),
                404 => format!("Model not found: {}", cfg.ai_model),
                429 => "Rate limited or out of credits (429) - check console.anthropic.com".into(),
                _ => format!("API error {code}: {msg}"),
            })
        }
        Err(e) => Err(format!("Could not reach Claude: {e}")),
    }
}

/// Locate the Claude Code CLI: the configured path, then PATH, the usual install spots, and the
/// copy bundled with the Claude desktop app (its folder name changes with every app update).
pub fn find_claude(custom: &str) -> Option<std::path::PathBuf> {
    use std::path::PathBuf;
    let custom = custom.trim();
    if !custom.is_empty() {
        let p = PathBuf::from(custom);
        return p.is_file().then_some(p);
    }
    if let Some(path) = std::env::var_os("PATH") {
        for dir in std::env::split_paths(&path) {
            for name in ["claude.exe", "claude.cmd"] {
                let p = dir.join(name);
                if p.is_file() {
                    return Some(p);
                }
            }
        }
    }
    let var = |k: &str| std::env::var_os(k).map(PathBuf::from);
    let mut fixed = Vec::new();
    if let Some(h) = var("USERPROFILE") {
        fixed.push(h.join(".local").join("bin").join("claude.exe"));
        fixed.push(h.join(".claude").join("local").join("claude.exe"));
    }
    if let Some(a) = var("APPDATA") {
        fixed.push(a.join("npm").join("claude.cmd"));
    }
    if let Some(p) = fixed.into_iter().find(|p| p.is_file()) {
        return Some(p);
    }
    // Claude desktop app: %LOCALAPPDATA%\Claude-Data\<id>\claude-code\<version>\<hash>\claude.exe
    let data = var("LOCALAPPDATA")?.join("Claude-Data");
    let version_key = |name: &str| -> Vec<u32> { name.split('.').filter_map(|p| p.parse().ok()).collect() };
    let mut best: Option<(Vec<u32>, PathBuf)> = None;
    for id in std::fs::read_dir(&data).ok()?.flatten() {
        let Ok(versions) = std::fs::read_dir(id.path().join("claude-code")) else { continue };
        for ver in versions.flatten() {
            let key = version_key(&ver.file_name().to_string_lossy());
            let Ok(hashes) = std::fs::read_dir(ver.path()) else { continue };
            for h in hashes.flatten() {
                let exe = h.path().join("claude.exe");
                if exe.is_file() && best.as_ref().map_or(true, |(k, _)| key > *k) {
                    best = Some((key.clone(), exe));
                }
            }
        }
    }
    best.map(|(_, p)| p)
}

const SYSTEM_PROMPT: &str = "You are a screenshot assistant. Each request is independent: there is no earlier conversation. The user gives you one screenshot and an instruction. Follow the instruction exactly and reply with only the answer, as briefly as it allows. Never ask follow-up questions, never refuse for lack of context, and never explain what you are doing.";

fn ask_cli(cfg: &Config, jpeg: &[u8]) -> Result<String, String> {
    let dir = std::env::temp_dir().join("SnapPick");
    std::fs::create_dir_all(&dir).map_err(|e| e.to_string())?;
    let stamp = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_millis())
        .unwrap_or(0);
    let path = dir.join(format!("ask_{stamp}.jpg"));
    std::fs::write(&path, jpeg).map_err(|e| e.to_string())?;
    let result = run_cli(cfg, &dir, &path);
    let _ = std::fs::remove_file(&path); // never leave screenshots lying around
    result
}

fn run_cli(cfg: &Config, dir: &std::path::Path, image: &std::path::Path) -> Result<String, String> {
    // No newlines: a .cmd shim (npm install) can't safely receive them as arguments.
    let prompt = format!(
        "{} The screenshot is the image file {} - read that file first, then answer.",
        full_prompt(cfg).replace(['\r', '\n'], " "),
        image.display()
    );
    let exe = find_claude(&cfg.ai_cli_path).ok_or_else(|| {
        if cfg.ai_cli_path.trim().is_empty() {
            "Claude Code CLI not found - install Claude Code or pick claude.exe in Settings".to_string()
        } else {
            format!("claude not found at {}", cfg.ai_cli_path.trim())
        }
    })?;
    let mut cmd = Command::new(&exe);
    cmd.current_dir(dir)
        .args(["-p", &prompt, "--allowedTools", "Read", "--output-format", "text"])
        // Every question is a fresh, stateless one-shot: no saved session, and Claude Code's long
        // agentic system prompt is replaced by a tiny one so answers stay short and on task.
        .args(["--no-session-persistence", "--disable-slash-commands", "--max-turns", "4"])
        .args(["--system-prompt", SYSTEM_PROMPT])
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .creation_flags(0x0800_0000); // CREATE_NO_WINDOW
    // Haiku unless the user picked something else (don't inherit Claude Code's own default).
    let model = if cfg.ai_cli_model.trim().is_empty() { "haiku" } else { cfg.ai_cli_model.trim() };
    cmd.args(["--model", model]);
    let mut child = cmd.spawn().map_err(|e| format!("Could not start claude: {e}"))?;

    let mut out = child.stdout.take().unwrap();
    let mut err = child.stderr.take().unwrap();
    let t_out = std::thread::spawn(move || {
        let mut s = String::new();
        let _ = out.read_to_string(&mut s);
        s
    });
    let t_err = std::thread::spawn(move || {
        let mut s = String::new();
        let _ = err.read_to_string(&mut s);
        s
    });

    let deadline = Instant::now() + Duration::from_secs(120);
    let status = loop {
        match child.try_wait() {
            Ok(Some(s)) => break s,
            Ok(None) if Instant::now() < deadline => std::thread::sleep(Duration::from_millis(100)),
            Ok(None) => {
                let _ = child.kill();
                return Err("Claude Code took longer than 2 minutes".into());
            }
            Err(e) => return Err(e.to_string()),
        }
    };
    let (stdout, stderr) = (t_out.join().unwrap_or_default(), t_err.join().unwrap_or_default());
    if status.success() && !stdout.trim().is_empty() {
        Ok(stdout.trim().to_string())
    } else {
        // Claude Code prints some errors (e.g. "login expired") on stdout rather than stderr.
        let why = stderr
            .lines()
            .chain(stdout.lines())
            .find(|l| !l.trim().is_empty())
            .unwrap_or("no output")
            .trim();
        Err(format!("Claude Code failed: {}", why.chars().take(200).collect::<String>()))
    }
}
