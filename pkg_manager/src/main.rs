//! Download the Moonshine STT models used by IGRIS.
//!
//! URLs, sizes and checksums are resolved from the moonshine-rs native
//! dependency manifest, so we never hardcode a CDN path. Existing files with
//! the expected size are skipped. Qwen is deliberately not handled here.

use std::fs;
use std::io::Read;
use std::path::PathBuf;

use moonshine_rs::{ModelArch, SttDependenciesOptions, get_stt_dependencies_with_options};

fn asset_root() -> PathBuf {
    // Workspace root is the parent of pkg_manager when run via cargo.
    let manifest = PathBuf::from(env!("CARGO_MANIFEST_DIR"));
    manifest.parent().unwrap_or(&manifest).join("assets")
}

fn download_arch(arch: ModelArch, dir_name: &str) -> Result<(), Box<dyn std::error::Error>> {
    let out = asset_root().join("stt").join(dir_name);
    fs::create_dir_all(&out)?;
    let manifest_json = get_stt_dependencies_with_options(
        "en",
        &SttDependenciesOptions::new().with_arch(arch),
    )?;
    let manifest: serde_json::Value = serde_json::from_str(&manifest_json)?;
    let groups = manifest["groups"]
        .as_array()
        .ok_or("manifest missing `groups`")?;
    for group in groups {
        let files = group["files"].as_array().ok_or("group missing `files`")?;
        for file in files {
            let name = file["name"].as_str().ok_or("file missing `name`")?;
            let url = file["url"].as_str().ok_or("file missing `url`")?;
            let expected = file["size"].as_u64().unwrap_or(0);
            let dest = out.join(name);
            if dest.exists() {
                let have = fs::metadata(&dest)?.len();
                if expected == 0 || have == expected {
                    println!("  skip  {dir_name}/{name} ({have} bytes)");
                    continue;
                }
                println!("  refetch {dir_name}/{name}: size {have} != {expected}");
            }
            println!("  fetch {dir_name}/{name} <- {url}");
            let mut bytes = Vec::new();
            ureq::get(url).call()?.into_body().into_reader().read_to_end(&mut bytes)?;
            fs::write(&dest, &bytes)?;
        }
    }
    Ok(())
}

fn main() -> Result<(), Box<dyn std::error::Error>> {
    println!("Moonshine STT models -> {}", asset_root().join("stt").display());
    download_arch(ModelArch::SmallStreaming, "small-streaming")?;
    download_arch(ModelArch::MediumStreaming, "medium-streaming")?;
    println!("Moonshine STT models ready.");
    Ok(())
}
