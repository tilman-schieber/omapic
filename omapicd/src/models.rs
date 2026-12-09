//! Model paths and automatic downloader for Stage 1 ONNX models:
//!   - InsightFace `buffalo_l` (`det_10g.onnx` SCRFD + `w600k_r50.onnx` ArcFace)
//!   - Hugging Face `onnx-community/siglip2-base-patch16-224-ONNX`
//!     (`vision_model.onnx`, `text_model.onnx`, `tokenizer.json`)

use std::fs::{self, File};
use std::io::{self, Read, Write};
use std::path::{Path, PathBuf};

const BUFFALO_URL: &str =
    "https://github.com/deepinsight/insightface/releases/download/v0.7/buffalo_l.zip";
const SIGLIP_BASE: &str =
    "https://huggingface.co/onnx-community/siglip2-base-patch16-224-ONNX/resolve/main";

pub struct ModelPaths {
    pub dir: PathBuf,
    pub face_det: PathBuf,
    pub face_rec: PathBuf,
    pub siglip_vision: PathBuf,
    pub siglip_text: PathBuf,
    pub siglip_tokenizer: PathBuf,
    pub siglip_vocab_cache: PathBuf,
}

pub fn default_models_dir() -> PathBuf {
    let data = std::env::var_os("XDG_DATA_HOME")
        .map(PathBuf::from)
        .filter(|p| p.is_absolute())
        .or_else(|| std::env::var_os("HOME").map(|h| PathBuf::from(h).join(".local/share")))
        .unwrap_or_else(|| PathBuf::from("/tmp"));
    data.join("omapic/models")
}

impl ModelPaths {
    pub fn resolve(override_dir: Option<&Path>) -> Self {
        let dir = override_dir.map(PathBuf::from).unwrap_or_else(default_models_dir);
        ModelPaths {
            face_det: dir.join("det_10g.onnx"),
            face_rec: dir.join("w600k_r50.onnx"),
            siglip_vision: dir.join("siglip2/vision_model.onnx"),
            siglip_text: dir.join("siglip2/text_model.onnx"),
            siglip_tokenizer: dir.join("siglip2/tokenizer.json"),
            siglip_vocab_cache: dir.join("siglip2/vocab_embeddings.bin"),
            dir,
        }
    }

    pub fn has_faces(&self) -> bool {
        self.face_det.is_file() && self.face_rec.is_file()
    }

    pub fn has_siglip(&self) -> bool {
        self.siglip_vision.is_file() && self.siglip_text.is_file() && self.siglip_tokenizer.is_file()
    }
}

pub fn pull_all(paths: &ModelPaths) -> Result<(), String> {
    fs::create_dir_all(&paths.dir).map_err(|e| format!("create models dir: {e}"))?;
    let client = reqwest::blocking::Client::builder()
        .timeout(std::time::Duration::from_secs(600))
        .build()
        .map_err(|e| format!("http client: {e}"))?;

    if !paths.has_faces() {
        println!("Downloading InsightFace buffalo_l (SCRFD + ArcFace)…");
        let zip_path = paths.dir.join("buffalo_l.zip.tmp");
        download_file(&client, BUFFALO_URL, &zip_path)?;
        extract_buffalo(&zip_path, &paths.face_det, &paths.face_rec)?;
        let _ = fs::remove_file(&zip_path);
        println!("  ✓ saved det_10g.onnx and w600k_r50.onnx");
    } else {
        println!("  ✓ face models already present");
    }

    let siglip_dir = paths.dir.join("siglip2");
    fs::create_dir_all(&siglip_dir).map_err(|e| format!("create siglip dir: {e}"))?;

    let required = [
        ("onnx/vision_model.onnx", &paths.siglip_vision),
        ("onnx/text_model.onnx", &paths.siglip_text),
        ("tokenizer.json", &paths.siglip_tokenizer),
    ];
    for (remote, dest) in required {
        if dest.is_file() {
            println!("  ✓ {} already present", dest.file_name().unwrap_or_default().to_string_lossy());
            continue;
        }
        let url = format!("{SIGLIP_BASE}/{remote}");
        println!("Downloading {remote}…");
        download_file(&client, &url, dest)?;
    }

    // Download optional external weight data files if the HF export uses them.
    for remote in ["onnx/vision_model.onnx_data", "onnx/text_model.onnx_data"] {
        let name = remote.rsplit('/').next().unwrap();
        let dest = siglip_dir.join(name);
        if dest.is_file() {
            continue;
        }
        let url = format!("{SIGLIP_BASE}/{remote}");
        if let Ok(resp) = client.head(&url).send() {
            if resp.status().is_success() {
                println!("Downloading {remote}…");
                download_file(&client, &url, &dest)?;
            }
        }
    }

    println!("All Stage 1 ONNX models ready in {}", paths.dir.display());
    Ok(())
}

fn download_file(client: &reqwest::blocking::Client, url: &str, dest: &Path) -> Result<(), String> {
    let mut resp = client
        .get(url)
        .send()
        .map_err(|e| format!("GET {url}: {e}"))?
        .error_for_status()
        .map_err(|e| format!("GET {url}: {e}"))?;
    let tmp = dest.with_extension("download.tmp");
    let mut out = File::create(&tmp).map_err(|e| format!("create {}: {e}", tmp.display()))?;
    let total = resp.content_length();
    let mut buf = [0u8; 65536];
    let mut written: u64 = 0;
    loop {
        let n = resp.read(&mut buf).map_err(|e| format!("read {url}: {e}"))?;
        if n == 0 {
            break;
        }
        out.write_all(&buf[..n]).map_err(|e| format!("write {}: {e}", tmp.display()))?;
        written += n as u64;
        if let Some(t) = total.filter(|&t| t > 0) {
            eprint!("\r  {:.1} / {:.1} MB ({:.0}%)", written as f64 / 1e6, t as f64 / 1e6, 100.0 * written as f64 / t as f64);
        }
    }
    if total.is_some() {
        eprintln!();
    }
    out.flush().map_err(|e| e.to_string())?;
    fs::rename(&tmp, dest).map_err(|e| format!("rename to {}: {e}", dest.display()))?;
    Ok(())
}

fn extract_buffalo(zip_path: &Path, det_dst: &Path, rec_dst: &Path) -> Result<(), String> {
    let file = File::open(zip_path).map_err(|e| format!("open zip: {e}"))?;
    let mut archive = zip::ZipArchive::new(file).map_err(|e| format!("read zip: {e}"))?;
    let mut found_det = false;
    let mut found_rec = false;
    for i in 0..archive.len() {
        let mut entry = archive.by_index(i).map_err(|e| e.to_string())?;
        let name = entry.name().to_string();
        let target = if name.ends_with("det_10g.onnx") {
            found_det = true;
            Some(det_dst)
        } else if name.ends_with("w600k_r50.onnx") {
            found_rec = true;
            Some(rec_dst)
        } else {
            None
        };
        if let Some(dst) = target {
            let mut out = File::create(dst).map_err(|e| format!("create {}: {e}", dst.display()))?;
            io::copy(&mut entry, &mut out).map_err(|e| format!("extract {name}: {e}"))?;
        }
    }
    if !found_det || !found_rec {
        return Err("buffalo_l.zip did not contain det_10g.onnx and w600k_r50.onnx".into());
    }
    Ok(())
}
