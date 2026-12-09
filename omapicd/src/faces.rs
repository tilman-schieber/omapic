//! ONNX face detection (InsightFace SCRFD `det_10g.onnx`), 5-point Umeyama
//! alignment to 112x112, and ArcFace (`w600k_r50.onnx`) 512-dim embeddings.

use std::path::Path;

use image::imageops::FilterType;
use image::{DynamicImage, RgbImage};
use ort::execution_providers::CUDAExecutionProvider;
use ort::session::Session;
use ort::value::Tensor;

use crate::cluster::normalize;
use crate::db::DetectedFace;

const DET_SIZE: u32 = 640;
const DET_SCORE_THRESHOLD: f32 = 0.50;
const NMS_IOU_THRESHOLD: f32 = 0.40;
const ARCFACE_SIZE: u32 = 112;

/// Standard ArcFace 112x112 reference 5-point landmarks
/// (left eye, right eye, nose, left mouth, right mouth).
const ARCFACE_DST: [(f32, f32); 5] = [
    (38.2946, 51.6963),
    (73.5318, 51.5014),
    (56.0252, 71.7366),
    (41.5493, 92.3655),
    (70.7299, 92.2041),
];

pub struct FacePipeline {
    detector: Session,
    recognizer: Session,
}

#[derive(Clone, Copy)]
struct RawDetection {
    x1: f32,
    y1: f32,
    x2: f32,
    y2: f32,
    score: f32,
    kps: [(f32, f32); 5],
}

pub fn build_ort_session(model_path: &Path, use_cuda: bool) -> Result<Session, String> {
    let mut builder = Session::builder().map_err(|e| format!("ort builder: {e}"))?;
    if use_cuda {
        if let Ok(b) = builder.with_execution_providers([CUDAExecutionProvider::default().build()]) {
            builder = b;
        } else {
            // Re-create cleanly for CPU fallback if CUDA EP fails to initialize.
            builder = Session::builder().map_err(|e| format!("ort builder: {e}"))?;
        }
    }
    builder
        .commit_from_file(model_path)
        .map_err(|e| format!("load ONNX {}: {e}", model_path.display()))
}

impl FacePipeline {
    pub fn load(det_model: &Path, rec_model: &Path, use_cuda: bool) -> Result<Self, String> {
        let detector = build_ort_session(det_model, use_cuda)?;
        let recognizer = build_ort_session(rec_model, use_cuda)?;
        Ok(FacePipeline { detector, recognizer })
    }

    /// Detect all faces in `img`, align each to 112x112, and compute 512-dim ArcFace embeddings.
    pub fn analyze(&mut self, img: &DynamicImage) -> Result<Vec<DetectedFace>, String> {
        let rgb = img.to_rgb8();
        let (orig_w, orig_h) = (rgb.width() as f32, rgb.height() as f32);
        if orig_w < 16.0 || orig_h < 16.0 {
            return Ok(Vec::new());
        }

        let detections = self.detect(&rgb)?;
        let mut out = Vec::with_capacity(detections.len());
        for det in detections {
            let aligned = align_face(&rgb, &det.kps);
            let embedding = self.embed(&aligned)?;
            let x = (det.x1 / orig_w).clamp(0.0, 1.0);
            let y = (det.y1 / orig_h).clamp(0.0, 1.0);
            let x2 = (det.x2 / orig_w).clamp(0.0, 1.0);
            let y2 = (det.y2 / orig_h).clamp(0.0, 1.0);
            out.push(DetectedFace {
                x,
                y,
                w: (x2 - x).max(0.0),
                h: (y2 - y).max(0.0),
                confidence: det.score,
                embedding,
            });
        }
        Ok(out)
    }

    fn detect(&mut self, rgb: &RgbImage) -> Result<Vec<RawDetection>, String> {
        let (w, h) = (rgb.width(), rgb.height());
        let scale = (DET_SIZE as f32 / w as f32).min(DET_SIZE as f32 / h as f32);
        let new_w = ((w as f32 * scale).round() as u32).clamp(1, DET_SIZE);
        let new_h = ((h as f32 * scale).round() as u32).clamp(1, DET_SIZE);
        let resized = image::imageops::resize(rgb, new_w, new_h, FilterType::Triangle);

        // NCHW float32 RGB normalized with (px - 127.5) / 128.0, top-left letterboxed.
        let plane = (DET_SIZE * DET_SIZE) as usize;
        let mut input = vec![0.0f32; 3 * plane];
        for y in 0..new_h {
            for x in 0..new_w {
                let p = resized.get_pixel(x, y).0;
                let idx = (y * DET_SIZE + x) as usize;
                input[idx] = (p[0] as f32 - 127.5) / 128.0;
                input[plane + idx] = (p[1] as f32 - 127.5) / 128.0;
                input[2 * plane + idx] = (p[2] as f32 - 127.5) / 128.0;
            }
        }

        let tensor = Tensor::from_array(([1usize, 3, DET_SIZE as usize, DET_SIZE as usize], input))
            .map_err(|e| format!("det input tensor: {e}"))?;
        let outputs = self.detector.run(ort::inputs![tensor]).map_err(|e| format!("det run: {e}"))?;

        // Match SCRFD outputs by shape: (N, 1)=score, (N, 4)=bbox, (N, 10)=kps
        // for strides 8 (N=12800), 16 (N=3200), 32 (N=800).
        let strides: [(usize, usize); 3] = [(8, 12800), (16, 3200), (32, 800)];
        let mut score_vecs: [Option<Vec<f32>>; 3] = [None, None, None];
        let mut bbox_vecs: [Option<Vec<f32>>; 3] = [None, None, None];
        let mut kps_vecs: [Option<Vec<f32>>; 3] = [None, None, None];

        for (_, value) in outputs.iter() {
            let Ok((shape, data)) = value.try_extract_tensor::<f32>() else { continue };
            let dims: Vec<usize> = shape.iter().map(|&d| d as usize).collect();
            let (rows, cols) = match dims.as_slice() {
                [r, c] => (*r, *c),
                [1, r, c] => (*r, *c),
                _ => continue,
            };
            if let Some(si) = strides.iter().position(|&(_, n)| n == rows) {
                match cols {
                    1 => score_vecs[si] = Some(data.to_vec()),
                    4 => bbox_vecs[si] = Some(data.to_vec()),
                    10 => kps_vecs[si] = Some(data.to_vec()),
                    _ => {}
                }
            }
        }

        let mut candidates = Vec::new();
        for (si, &(stride, _)) in strides.iter().enumerate() {
            let (Some(scores), Some(bboxes), Some(kps)) = (&score_vecs[si], &bbox_vecs[si], &kps_vecs[si]) else {
                continue;
            };
            let grid = DET_SIZE as usize / stride;
            let stride_f = stride as f32;
            for gy in 0..grid {
                for gx in 0..grid {
                    let cx = gx as f32 * stride_f;
                    let cy = gy as f32 * stride_f;
                    for a in 0..2 {
                        let idx = (gy * grid + gx) * 2 + a;
                        let score = scores[idx];
                        if score < DET_SCORE_THRESHOLD {
                            continue;
                        }
                        let b = &bboxes[idx * 4..idx * 4 + 4];
                        let x1 = (cx - b[0] * stride_f) / scale;
                        let y1 = (cy - b[1] * stride_f) / scale;
                        let x2 = (cx + b[2] * stride_f) / scale;
                        let y2 = (cy + b[3] * stride_f) / scale;
                        let k = &kps[idx * 10..idx * 10 + 10];
                        let mut pts = [(0.0f32, 0.0f32); 5];
                        for p in 0..5 {
                            pts[p] = ((cx + k[p * 2] * stride_f) / scale, (cy + k[p * 2 + 1] * stride_f) / scale);
                        }
                        candidates.push(RawDetection { x1, y1, x2, y2, score, kps: pts });
                    }
                }
            }
        }
        Ok(nms(candidates))
    }

    fn embed(&mut self, aligned: &RgbImage) -> Result<Vec<f32>, String> {
        let plane = (ARCFACE_SIZE * ARCFACE_SIZE) as usize;
        let mut input = vec![0.0f32; 3 * plane];
        for y in 0..ARCFACE_SIZE {
            for x in 0..ARCFACE_SIZE {
                let p = aligned.get_pixel(x, y).0;
                let idx = (y * ARCFACE_SIZE + x) as usize;
                input[idx] = (p[0] as f32 - 127.5) / 127.5;
                input[plane + idx] = (p[1] as f32 - 127.5) / 127.5;
                input[2 * plane + idx] = (p[2] as f32 - 127.5) / 127.5;
            }
        }
        let tensor = Tensor::from_array(([1usize, 3, ARCFACE_SIZE as usize, ARCFACE_SIZE as usize], input))
            .map_err(|e| format!("rec input tensor: {e}"))?;
        let outputs = self.recognizer.run(ort::inputs![tensor]).map_err(|e| format!("rec run: {e}"))?;
        let (_, data) = outputs[0]
            .try_extract_tensor::<f32>()
            .map_err(|e| format!("rec extract: {e}"))?;
        let mut emb = data.to_vec();
        normalize(&mut emb);
        Ok(emb)
    }
}

fn nms(mut dets: Vec<RawDetection>) -> Vec<RawDetection> {
    dets.sort_by(|a, b| b.score.total_cmp(&a.score));
    let mut kept: Vec<RawDetection> = Vec::new();
    for det in dets {
        if kept.iter().all(|k| iou(k, &det) < NMS_IOU_THRESHOLD) {
            kept.push(det);
        }
    }
    kept
}

fn iou(a: &RawDetection, b: &RawDetection) -> f32 {
    let ix1 = a.x1.max(b.x1);
    let iy1 = a.y1.max(b.y1);
    let ix2 = a.x2.min(b.x2);
    let iy2 = a.y2.min(b.y2);
    let inter = (ix2 - ix1).max(0.0) * (iy2 - iy1).max(0.0);
    let area_a = (a.x2 - a.x1).max(0.0) * (a.y2 - a.y1).max(0.0);
    let area_b = (b.x2 - b.x1).max(0.0) * (b.y2 - b.y1).max(0.0);
    let union = area_a + area_b - inter;
    if union > 1e-6 { inter / union } else { 0.0 }
}

/// 2D similarity transform (Umeyama closed-form) mapping `src` 5-point landmarks
/// onto ArcFace's canonical 112x112 positions, then bilinearly warping the image.
pub fn align_face(img: &RgbImage, src: &[(f32, f32); 5]) -> RgbImage {
    let mean = |pts: &[(f32, f32); 5]| {
        let (sx, sy) = pts.iter().fold((0.0f32, 0.0f32), |(ax, ay), &(x, y)| (ax + x, ay + y));
        (sx / 5.0, sy / 5.0)
    };
    let (sx, sy) = mean(src);
    let (dx, dy) = mean(&ARCFACE_DST);

    let mut denom = 0.0f32;
    let mut num_a = 0.0f32;
    let mut num_b = 0.0f32;
    for i in 0..5 {
        let px = src[i].0 - sx;
        let py = src[i].1 - sy;
        let qx = ARCFACE_DST[i].0 - dx;
        let qy = ARCFACE_DST[i].1 - dy;
        denom += px * px + py * py;
        num_a += px * qx + py * qy;
        num_b += px * qy - py * qx;
    }
    let (a, b) = if denom > 1e-6 { (num_a / denom, num_b / denom) } else { (1.0, 0.0) };
    let tx = dx - (a * sx - b * sy);
    let ty = dy - (b * sx + a * sy);
    let det = (a * a + b * b).max(1e-6);

    let (w, h) = (img.width() as i32, img.height() as i32);
    let mut out = RgbImage::new(ARCFACE_SIZE, ARCFACE_SIZE);
    for v in 0..ARCFACE_SIZE {
        for u in 0..ARCFACE_SIZE {
            let ux = u as f32 - tx;
            let vy = v as f32 - ty;
            let fx = (a * ux + b * vy) / det;
            let fy = (-b * ux + a * vy) / det;
            out.put_pixel(u, v, sample_bilinear(img, w, h, fx, fy));
        }
    }
    out
}

fn sample_bilinear(img: &RgbImage, w: i32, h: i32, x: f32, y: f32) -> image::Rgb<u8> {
    if x < 0.0 || y < 0.0 || x > (w - 1) as f32 || y > (h - 1) as f32 {
        return image::Rgb([0, 0, 0]);
    }
    let x0 = x.floor() as i32;
    let y0 = y.floor() as i32;
    let x1 = (x0 + 1).min(w - 1);
    let y1 = (y0 + 1).min(h - 1);
    let wx = x - x0 as f32;
    let wy = y - y0 as f32;
    let p00 = img.get_pixel(x0 as u32, y0 as u32).0;
    let p10 = img.get_pixel(x1 as u32, y0 as u32).0;
    let p01 = img.get_pixel(x0 as u32, y1 as u32).0;
    let p11 = img.get_pixel(x1 as u32, y1 as u32).0;
    let mut rgb = [0u8; 3];
    for c in 0..3 {
        let top = p00[c] as f32 * (1.0 - wx) + p10[c] as f32 * wx;
        let bot = p01[c] as f32 * (1.0 - wx) + p11[c] as f32 * wx;
        rgb[c] = (top * (1.0 - wy) + bot * wy).round().clamp(0.0, 255.0) as u8;
    }
    image::Rgb(rgb)
}
