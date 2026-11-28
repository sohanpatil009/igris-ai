//! Optional image understanding via Cactus Mirage, run as a Python sidecar.
//!
//! Mirage is a standalone `.cact` vision model (not a llama.cpp GGUF), so it
//! cannot be attached to LFM3/Qwen as an mmproj. Instead it describes an
//! image in plain text, and that description is prefixed to the normal chat
//! prompt. Text-only chats are completely unaffected.

use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use windows::Win32::Graphics::Gdi::{
    BI_RGB, BITMAPINFO, BITMAPINFOHEADER, BitBlt, CreateCompatibleDC, CreateDIBSection,
    DIB_RGB_COLORS, DeleteDC, DeleteObject, GetDC, GetDeviceCaps, HGDIOBJ, HORZRES,
    ReleaseDC, SRCCOPY, SelectObject, VERTRES,
};

/// Capture the primary monitor as RGB bytes (top-down, row-major).
/// Kept here (not in a tool module) because this build has MCP tools only;
/// vision verification still needs a screen grab.
pub(crate) fn capture_screen_rgb() -> Result<(u32, u32, Vec<u8>), String> {
    unsafe {
        let hdc = GetDC(None);
        if hdc.is_invalid() {
            return Err("screen capture: GetDC failed".to_string());
        }
        let w = GetDeviceCaps(Some(hdc), HORZRES);
        let h = GetDeviceCaps(Some(hdc), VERTRES);
        if w <= 0 || h <= 0 {
            ReleaseDC(None, hdc);
            return Err("screen capture: dimensions unavailable".to_string());
        }
        let mut bmi = BITMAPINFO::default();
        bmi.bmiHeader = BITMAPINFOHEADER {
            biSize: std::mem::size_of::<BITMAPINFOHEADER>() as u32,
            biWidth: w,
            biHeight: -h,
            biPlanes: 1,
            biBitCount: 32,
            biCompression: BI_RGB.0,
            ..Default::default()
        };
        let mut bits: *mut core::ffi::c_void = std::ptr::null_mut();
        let hbmp = match CreateDIBSection(Some(hdc), &bmi, DIB_RGB_COLORS, &mut bits, None, 0) {
            Ok(bmp) => bmp,
            Err(e) => {
                ReleaseDC(None, hdc);
                return Err(format!("screen capture: CreateDIBSection failed: {e}"));
            }
        };
        let mem = CreateCompatibleDC(Some(hdc));
        if mem.is_invalid() {
            let _ = DeleteObject(HGDIOBJ(hbmp.0));
            ReleaseDC(None, hdc);
            return Err("screen capture: CreateCompatibleDC failed".to_string());
        }
        let old = SelectObject(mem, HGDIOBJ(hbmp.0));
        let blt = BitBlt(mem, 0, 0, w, h, Some(hdc), 0, 0, SRCCOPY).is_ok();
        let len = (w as usize) * (h as usize) * 4;
        let mut rgb = Vec::with_capacity((w as usize) * (h as usize) * 3);
        if blt {
            let px = std::slice::from_raw_parts(bits as *const u8, len);
            for quad in px.chunks_exact(4) {
                rgb.push(quad[2]); // R (BGRA)
                rgb.push(quad[1]); // G
                rgb.push(quad[0]); // B
            }
        }
        SelectObject(mem, old);
        let _ = DeleteObject(HGDIOBJ(hbmp.0));
        let _ = DeleteDC(mem);
        ReleaseDC(None, hdc);
        if !blt {
            return Err("screen capture: BitBlt failed".to_string());
        }
        Ok((w as u32, h as u32, rgb))
    }
}

/// Locate `scripts/mirage_describe.py` relative to the resolved assets root,
/// with a CWD fallback for the common workspace-root launch.
fn script_path() -> PathBuf {
    let assets = crate::paths::asset_root();
    let candidate = assets
        .parent()
        .map(|p| p.join("scripts\\mirage_describe.py"))
        .unwrap_or_default();
    if candidate.is_file() {
        candidate
    } else {
        PathBuf::from("scripts\\mirage_describe.py")
    }
}

/// Capture the whole screen and ask Mirage what is actually visible.
/// Used after IGRIS opens an app so the LLM can confirm the right window
/// appeared instead of trusting "Launched <app>" alone.
pub fn describe_screen() -> Result<String, String> {
    let (w, h, rgb) = capture_screen_rgb()?;
    let path = std::env::temp_dir().join("igris-screen-verify.png");
    image::save_buffer(&path, &rgb, w, h, image::ColorType::Rgb8)
        .map_err(|e| format!("could not save screen capture: {e}"))?;
    let out = describe_image(&path)?;
    let _ = std::fs::remove_file(&path);
    let mut s = out.replace('\n', " ").split_whitespace().collect::<Vec<_>>().join(" ");
    if s.chars().count() > 600 {
        s = s.chars().take(600).collect::<String>() + "...";
    }
    Ok(s)
}

/// Describe `image` with the locally provisioned Mirage weights.
/// Returns a short plain-text summary suitable for prepending to a prompt.
pub fn describe_image(image: &Path) -> Result<String, String> {
    if !image.is_file() {
        return Err(format!("image not found: {}", image.display()));
    }
    let script = script_path();
    if !script.is_file() {
        return Err(format!("vision helper not found: {}", script.display()));
    }
    let weights = crate::paths::asset("mirage\\mirage.cact");
    if !weights.is_file() {
        return Err(format!(
            "Mirage weights not found: {} (download from Cactus-Compute/mirage)",
            weights.display()
        ));
    }
    let python = std::env::var("MOON_PYTHON").unwrap_or_else(|_| "python".to_string());
    let output = Command::new(&python)
        .arg(&script)
        .arg(image)
        .arg(&weights)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .output()
        .map_err(|e| format!("could not start {python}: {e}"))?;
    let text = String::from_utf8_lossy(&output.stdout).trim().to_string();
    if output.status.success() && !text.is_empty() {
        Ok(text)
    } else {
        let err = String::from_utf8_lossy(&output.stderr).trim().to_string();
        Err(format!(
            "Mirage failed ({}): {}",
            output.status,
            if err.is_empty() { "no details" } else { &err }
        ))
    }
}

/// A located UI element: centre coordinates in screenshot pixels plus the
/// label Mirage matched, for coordinate-based browser clicks.
#[derive(Debug, Clone)]
pub struct LocatedElement {
    pub x: f64,
    pub y: f64,
    pub name: String,
    pub score: f64,
}

/// Ask Mirage which detected object/text best matches `query` in `image`.
pub fn locate_in_image(image: &Path, query: &str) -> Result<LocatedElement, String> {
    if !image.is_file() {
        return Err(format!("image not found: {}", image.display()));
    }
    let script = script_path();
    let weights = crate::paths::asset("mirage\\mirage.cact");
    if !script.is_file() || !weights.is_file() {
        return Err("vision helper or Mirage weights missing".into());
    }
    let python = std::env::var("MOON_PYTHON").unwrap_or_else(|_| "python".to_string());
    let output = Command::new(&python)
        .arg(&script)
        .arg("locate")
        .arg(image)
        .arg(&weights)
        .arg(query)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .output()
        .map_err(|e| format!("could not start {python}: {e}"))?;
    let text = String::from_utf8_lossy(&output.stdout).trim().to_string();
    if !output.status.success() {
        return Err(format!(
            "Mirage locate failed: {}",
            String::from_utf8_lossy(&output.stderr).trim()
        ));
    }
    let v: serde_json::Value =
        serde_json::from_str(&text).map_err(|e| format!("bad locate result: {e}"))?;
    let x = v["x"].as_f64().ok_or("no x in locate result")?;
    let y = v["y"].as_f64().ok_or("no y in locate result")?;
    Ok(LocatedElement {
        x,
        y,
        name: v["name"].as_str().unwrap_or("").to_string(),
        score: v["score"].as_f64().unwrap_or(0.0),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn vision_rejects_missing_image_before_spawning_python() {
        let err = describe_image(Path::new("Z:/definitely/missing.png")).unwrap_err();
        assert!(err.contains("image not found"));
    }
}
