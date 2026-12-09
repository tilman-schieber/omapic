//! Fast zero-shot photography tagger using SigLIP 2 ONNX (`vision_model.onnx`
//! + `text_model.onnx`). Tag text embeddings are computed once and cached on
//! disk so startup is instant and per-image tagging is a single dot product.

use std::fs;
use std::path::Path;

use image::DynamicImage;
use image::imageops::FilterType;
use ort::session::Session;
use ort::value::Tensor;
use tokenizers::Tokenizer;

use crate::cluster::{cosine, normalize};
use crate::faces::build_ort_session;
use crate::models::ModelPaths;

const IMG_SIZE: u32 = 224;
const MAX_TEXT_LEN: usize = 64;
/// SigLIP 2 base calibration (maps raw cosine ~0.112 -> 0.50 confidence).
const LOGIT_SCALE: f32 = 115.0;
const LOGIT_BIAS: f32 = -12.9;
const MIN_TAG_CONFIDENCE: f32 = 0.50;
const MAX_TAGS_PER_IMAGE: usize = 8;

/// Curated photography vocabulary covering scenes, subjects, lighting, seasons,
/// events, and technical styles.
pub const VOCABULARY: &[(&str, &str)] = &[
    // People & social
    ("portrait", "a portrait photograph of a person"),
    ("selfie", "a selfie photograph"),
    ("group", "a group photo of several people together"),
    ("family", "a family photograph"),
    ("friends", "friends hanging out together"),
    ("child", "a photograph of a child or toddler"),
    ("baby", "a photograph of a baby"),
    ("couple", "a romantic couple together"),
    ("wedding", "a wedding celebration"),
    ("party", "a party or celebration"),
    ("concert", "a live music concert or festival"),
    ("crowd", "a large crowd of people"),
    ("silhouette", "a silhouette against bright light"),
    // Nature & landscapes
    ("landscape", "a scenic landscape photograph"),
    ("mountain", "mountains and alpine peaks"),
    ("hiking", "hiking on a mountain trail"),
    ("forest", "a dense forest with trees"),
    ("lake", "a calm lake reflecting the sky"),
    ("river", "a flowing river or stream"),
    ("waterfall", "a waterfall"),
    ("beach", "a sandy beach by the sea"),
    ("ocean", "the open ocean and waves"),
    ("coast", "a rocky coastline and cliffs"),
    ("island", "a tropical or scenic island"),
    ("desert", "a desert with sand dunes"),
    ("valley", "a wide scenic valley"),
    ("meadow", "a green grassy meadow or field"),
    ("garden", "a lush garden with plants"),
    ("park", "a public park with trees and paths"),
    ("flower", "close-up of colorful flowers"),
    ("tree", "trees and foliage"),
    ("sky", "a dramatic sky with clouds"),
    ("clouds", "dramatic clouds in the sky"),
    ("stars", "a starry night sky or milky way"),
    ("moon", "the moon in the sky"),
    ("rainbow", "a rainbow in the sky"),
    // Weather & seasons
    ("sunset", "a colorful sunset"),
    ("sunrise", "a glowing sunrise"),
    ("golden hour", "warm golden hour sunlight"),
    ("night", "a nighttime photograph"),
    ("fog", "foggy or misty weather"),
    ("rain", "rainy weather and wet surfaces"),
    ("snow", "snow-covered winter scenery"),
    ("winter", "a winter scene"),
    ("autumn", "autumn foliage with orange and red leaves"),
    ("spring", "spring blossoms and fresh green leaves"),
    ("summer", "a bright sunny summer day"),
    // Urban & architecture
    ("city", "a city skyline or urban scene"),
    ("street", "street photography in a city"),
    ("architecture", "interesting building architecture"),
    ("building", "an exterior view of a building"),
    ("bridge", "a bridge over water or a canyon"),
    ("church", "a historic church or cathedral"),
    ("castle", "a castle or historic fortress"),
    ("ruins", "ancient ruins or historical monument"),
    ("museum", "inside a museum or art gallery"),
    ("market", "a lively street market"),
    ("cafe", "a cozy cafe or coffee shop"),
    ("restaurant", "inside a restaurant or dining room"),
    ("bar", "a bar or pub"),
    ("interior", "an indoor room interior"),
    ("home", "a cozy home living space"),
    ("kitchen", "a kitchen"),
    ("office", "a workspace or desk with a computer"),
    ("library", "a library with bookshelves"),
    ("neon", "neon lights at night"),
    ("graffiti", "street art or graffiti on a wall"),
    ("train station", "a train station or subway platform"),
    ("airport", "an airport terminal or runway"),
    // Travel & vehicles
    ("travel", "a travel vacation photograph"),
    ("road", "a scenic road or highway"),
    ("car", "a car or automobile"),
    ("motorcycle", "a motorcycle"),
    ("bicycle", "a bicycle or cycling"),
    ("train", "a train or railway"),
    ("airplane", "an airplane or view from an airplane window"),
    ("boat", "a boat or sailboat on water"),
    ("ship", "a large ship or ferry"),
    ("harbor", "a harbor or marina with boats"),
    ("camping", "camping outdoors with a tent or campfire"),
    // Animals
    ("dog", "a dog"),
    ("cat", "a cat"),
    ("bird", "a wild bird"),
    ("wildlife", "wild animals in nature"),
    ("horse", "a horse"),
    ("cow", "a cow or farm animals"),
    ("deer", "a deer in the wild"),
    ("fish", "fish or underwater marine life"),
    ("insect", "a butterfly, bee, or insect"),
    ("pet", "a household pet"),
    // Food & drink
    ("food", "a plate of delicious food"),
    ("coffee", "a cup of coffee or espresso"),
    ("wine", "a glass of wine"),
    ("beer", "a glass of beer"),
    ("cocktail", "a cocktail drink"),
    ("dessert", "cake, pastry, or sweet dessert"),
    ("pizza", "a pizza"),
    ("breakfast", "a breakfast meal"),
    ("cooking", "cooking or preparing food"),
    // Sports & activities
    ("sports", "people playing sports"),
    ("skiing", "skiing or snowboarding on snow"),
    ("swimming", "swimming in a pool or sea"),
    ("surfing", "surfing ocean waves"),
    ("running", "running or jogging"),
    ("climbing", "rock climbing or mountaineering"),
    ("cycling", "road or mountain biking"),
    ("football", "playing soccer or football"),
    ("music", "musical instruments or playing music"),
    ("reading", "reading a book"),
    ("art", "a painting, drawing, or artwork"),
    ("sculpture", "a statue or sculpture"),
    // Style & technical / utility
    ("black and white", "a black and white monochrome photograph"),
    ("macro", "an extreme close-up macro photograph"),
    ("aerial", "an aerial drone view from above"),
    ("reflection", "a mirror-like reflection in water or glass"),
    ("minimalist", "a clean minimalist composition"),
    ("bokeh", "shallow depth of field with blurry bokeh background"),
    ("long exposure", "long exposure motion blur or light trails"),
    ("fireworks", "fireworks exploding in the night sky"),
    ("document", "a photographed paper document or printed page"),
    ("receipt", "a store receipt or invoice"),
    ("screenshot", "a computer or phone screen screenshot"),
    ("whiteboard", "a whiteboard or blackboard with notes"),
    ("sign", "a street sign, poster, or printed text"),
    ("blurry", "an out-of-focus blurry photograph"),
];

pub struct SiglipTagger {
    vision: Session,
    vocab_embs: Vec<(String, Vec<f32>)>,
}

impl SiglipTagger {
    pub fn load(paths: &ModelPaths, use_cuda: bool) -> Result<Self, String> {
        let vision = build_ort_session(&paths.siglip_vision, use_cuda)?;
        let vocab_embs = load_or_build_vocab(paths, use_cuda)?;
        Ok(SiglipTagger { vision, vocab_embs })
    }

    /// Encode `img` and return top tags with calibrated SigLIP confidence >= 0.50.
    pub fn tag(&mut self, img: &DynamicImage) -> Result<Vec<(String, f32)>, String> {
        let rgb = img.resize_exact(IMG_SIZE, IMG_SIZE, FilterType::Triangle).to_rgb8();
        let plane = (IMG_SIZE * IMG_SIZE) as usize;
        let mut input = vec![0.0f32; 3 * plane];
        for y in 0..IMG_SIZE {
            for x in 0..IMG_SIZE {
                let p = rgb.get_pixel(x, y).0;
                let idx = (y * IMG_SIZE + x) as usize;
                input[idx] = p[0] as f32 / 127.5 - 1.0;
                input[plane + idx] = p[1] as f32 / 127.5 - 1.0;
                input[2 * plane + idx] = p[2] as f32 / 127.5 - 1.0;
            }
        }
        let tensor = Tensor::from_array(([1usize, 3, IMG_SIZE as usize, IMG_SIZE as usize], input))
            .map_err(|e| format!("siglip vision input: {e}"))?;
        let outputs = self
            .vision
            .run(ort::inputs!["pixel_values" => tensor])
            .map_err(|e| format!("siglip vision run: {e}"))?;

        let mut emb = extract_2d_embedding(&outputs, "image_embeds")?;
        normalize(&mut emb);

        let mut scored: Vec<(String, f32)> = self
            .vocab_embs
            .iter()
            .map(|(tag, temb)| {
                let sim = cosine(&emb, temb);
                let logit = LOGIT_SCALE * sim + LOGIT_BIAS;
                let conf = 1.0 / (1.0 + (-logit).exp());
                (tag.clone(), conf)
            })
            .filter(|(_, conf)| *conf >= MIN_TAG_CONFIDENCE)
            .collect();
        scored.sort_by(|a, b| b.1.total_cmp(&a.1));
        scored.truncate(MAX_TAGS_PER_IMAGE);
        Ok(scored)
    }
}

fn extract_2d_embedding(outputs: &ort::session::SessionOutputs<'_>, preferred: &str) -> Result<Vec<f32>, String> {
    if let Some(val) = outputs.get(preferred) {
        if let Ok((_, data)) = val.try_extract_tensor::<f32>() {
            return Ok(data.to_vec());
        }
    }
    if let Some(val) = outputs.get("pooler_output") {
        if let Ok((_, data)) = val.try_extract_tensor::<f32>() {
            return Ok(data.to_vec());
        }
    }
    // Fallback: pick the first rank-2 output tensor [1, D].
    for (_, val) in outputs.iter() {
        if let Ok((shape, data)) = val.try_extract_tensor::<f32>() {
            if shape.len() == 2 && shape[0] == 1 {
                return Ok(data.to_vec());
            }
        }
    }
    Err("could not find 2D embedding output in SigLIP ONNX model".into())
}

fn load_or_build_vocab(paths: &ModelPaths, use_cuda: bool) -> Result<Vec<(String, Vec<f32>)>, String> {
    if let Some(cached) = try_load_vocab_cache(&paths.siglip_vocab_cache) {
        if cached.len() == VOCABULARY.len()
            && cached.iter().zip(VOCABULARY).all(|((k, _), (v, _))| k == v)
        {
            return Ok(cached);
        }
    }

    eprintln!("Pre-encoding {} SigLIP vocabulary tags (cached for future runs)…", VOCABULARY.len());
    let mut text_session = build_ort_session(&paths.siglip_text, use_cuda)?;
    let tokenizer = Tokenizer::from_file(&paths.siglip_tokenizer)
        .map_err(|e| format!("load siglip tokenizer: {e}"))?;
    let pad_id = tokenizer.token_to_id("<pad>").or_else(|| tokenizer.token_to_id("[PAD]")).unwrap_or(0) as i64;
    let eos_id = tokenizer.token_to_id("</s>").or_else(|| tokenizer.token_to_id("<eos>")).unwrap_or(1) as i64;

    let mut embs = Vec::with_capacity(VOCABULARY.len());
    for &(tag, prompt) in VOCABULARY {
        // SigLIP 2 was trained on lowercase text with trailing EOS.
        let text = format!("this is a photo of {}.", prompt.to_lowercase());
        let encoding = tokenizer.encode(text, false).map_err(|e| format!("tokenize: {e}"))?;
        let mut ids: Vec<i64> = encoding.get_ids().iter().map(|&id| id as i64).collect();
        if ids.len() >= MAX_TEXT_LEN {
            ids.truncate(MAX_TEXT_LEN - 1);
        }
        if ids.last().copied() != Some(eos_id) {
            ids.push(eos_id);
        }
        while ids.len() < MAX_TEXT_LEN {
            ids.push(pad_id);
        }
        let tensor = Tensor::from_array(([1usize, MAX_TEXT_LEN], ids))
            .map_err(|e| format!("siglip text input: {e}"))?;
        let outputs = text_session
            .run(ort::inputs!["input_ids" => tensor])
            .map_err(|e| format!("siglip text run: {e}"))?;
        let mut emb = extract_2d_embedding(&outputs, "text_embeds")?;
        normalize(&mut emb);
        embs.push((tag.to_string(), emb));
    }

    let _ = save_vocab_cache(&paths.siglip_vocab_cache, &embs);
    Ok(embs)
}

fn save_vocab_cache(path: &Path, embs: &[(String, Vec<f32>)]) -> Result<(), String> {
    let dim = embs.first().map_or(0, |(_, v)| v.len());
    let mut bytes = Vec::new();
    bytes.extend_from_slice(&(embs.len() as u32).to_le_bytes());
    bytes.extend_from_slice(&(dim as u32).to_le_bytes());
    for (tag, vec) in embs {
        let tb = tag.as_bytes();
        bytes.extend_from_slice(&(tb.len() as u32).to_le_bytes());
        bytes.extend_from_slice(tb);
        for &v in vec {
            bytes.extend_from_slice(&v.to_le_bytes());
        }
    }
    fs::write(path, bytes).map_err(|e| e.to_string())
}

fn try_load_vocab_cache(path: &Path) -> Option<Vec<(String, Vec<f32>)>> {
    let data = fs::read(path).ok()?;
    let mut cur = data.as_slice();
    let read_u32 = |c: &mut &[u8]| -> Option<u32> {
        let (head, rest) = c.split_at_checked(4)?;
        *c = rest;
        Some(u32::from_le_bytes([head[0], head[1], head[2], head[3]]))
    };
    let count = read_u32(&mut cur)? as usize;
    let dim = read_u32(&mut cur)? as usize;
    let mut out = Vec::with_capacity(count);
    for _ in 0..count {
        let tlen = read_u32(&mut cur)? as usize;
        let (tbytes, rest) = cur.split_at_checked(tlen)?;
        cur = rest;
        let tag = String::from_utf8(tbytes.to_vec()).ok()?;
        let (vbytes, rest) = cur.split_at_checked(dim * 4)?;
        cur = rest;
        let vec = vbytes
            .chunks_exact(4)
            .map(|b| f32::from_le_bytes([b[0], b[1], b[2], b[3]]))
            .collect();
        out.push((tag, vec));
    }
    Some(out)
}
