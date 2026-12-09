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
        "messages": [{
            "role": "user",
            "content": [
                { "type": "image", "source": {
                    "type": "base64", "media_type": "image/jpeg",
                    "data": base64::engine::general_purpose::STANDARD.encode(jpeg) } },
                { "type": "text", "text": cfg.ai_prompt }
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
        cfg.ai_prompt.replace(['\r', '\n'], " "),
        image.display()
    );
    let candidates: Vec<String> = if cfg.ai_cli_path.trim().is_empty() {
        vec!["claude".into(), "claude.cmd".into()]
    } else {
        vec![cfg.ai_cli_path.trim().to_string()]
    };
    let mut child = None;
    for exe in &candidates {
        let mut cmd = Command::new(exe);
        cmd.current_dir(dir)
            .args(["-p", &prompt, "--allowedTools", "Read", "--output-format", "text"])
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .creation_flags(0x0800_0000); // CREATE_NO_WINDOW
        if !cfg.ai_cli_model.trim().is_empty() {
            cmd.args(["--model", cfg.ai_cli_model.trim()]);
        }
        match cmd.spawn() {
            Ok(c) => {
                child = Some(c);
                break;
            }
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => continue,
            Err(e) => return Err(format!("Could not start claude: {e}")),
        }
    }
    let mut child = child.ok_or("Claude Code CLI not found - install it or set its path in Settings")?;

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
        let why = stderr.lines().find(|l| !l.trim().is_empty()).unwrap_or("no output").trim();
        Err(format!("Claude Code failed: {}", why.chars().take(160).collect::<String>()))
    }
}
