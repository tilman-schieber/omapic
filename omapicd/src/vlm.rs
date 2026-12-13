//! Stage 2 rich caption & open-ended tag generation via local Ollama VLM
//! (default `qwen3-vl:8b`, configurable via `--model` / `OMAPICD_MODEL`).

use std::io::Cursor;
use std::time::Duration;

use base64::Engine;
use image::DynamicImage;
use image::codecs::jpeg::JpegEncoder;
use serde::{Deserialize, Serialize};

pub const DEFAULT_OLLAMA_URL: &str = "http://127.0.0.1:11434";
pub const DEFAULT_VLM_MODEL: &str = "qwen3-vl:8b-instruct";
const MAX_VLM_EDGE: u32 = 1024;

/// Overly broad filler tags that add noise to autocomplete and search.
const GENERIC_TAG_STOPLIST: &[&str] = &[
    "child", "children", "kid", "kids", "toddler", "boy", "boys", "girl", "girls",
    "man", "men", "woman", "women", "person", "people", "human", "humans",
    "family", "friends", "friend", "group", "gathering",
    "outdoor", "outdoors", "outside", "indoor", "indoors", "inside",
    "nature", "natural", "greenery", "foliage", "tree", "trees", "plant", "plants", "grass",
    "sunny", "sunlight", "sunshine", "daylight", "daytime", "bright", "light", "shadow", "shadows",
    "landscape", "scenery", "scenic", "view", "background", "sky",
    "photo", "photograph", "photography", "picture", "image", "snapshot", "candid", "moment",
    "smiling", "smile", "happy", "joy", "fun", "playful", "posing", "standing", "sitting", "looking",
    "casual", "everyday", "lifestyle", "summer day", "warm", "colorful",
];

fn normalize_tag(raw: &str) -> Option<String> {
    let tag = raw.trim().trim_start_matches('#').to_lowercase();
    if tag.is_empty() || tag.len() > 32 {
        return None;
    }
    let normalized = match tag.as_str() {
        "mountains" => "mountain",
        "beaches" => "beach",
        "flowers" => "flower",
        "rocks" => "rock",
        "boats" => "boat",
        "dogs" => "dog",
        "cats" => "cat",
        "bicycles" | "bikes" => "bicycle",
        "streets" => "street",
        "buildings" => "building",
        "bridges" => "bridge",
        "clouds" => "cloud",
        "waves" => "wave",
        "shadows" => "shadow",
        other => other,
    };
    if GENERIC_TAG_STOPLIST.contains(&normalized) {
        return None;
    }
    Some(normalized.to_string())
}

pub struct VlmClient {
    client: reqwest::blocking::Client,
    base_url: String,
    pub model: String,
}

#[derive(Debug, Deserialize)]
pub struct VlmResult {
    #[serde(default)]
    pub caption: String,
    #[serde(default)]
    pub tags: Vec<String>,
}

#[derive(Serialize)]
struct ChatRequest<'a> {
    model: &'a str,
    stream: bool,
    think: bool,
    format: serde_json::Value,
    messages: Vec<ChatMessage<'a>>,
    options: ChatOptions,
}

#[derive(Serialize)]
struct ChatOptions {
    temperature: f32,
    num_predict: i32,
}

#[derive(Serialize)]
struct ChatMessage<'a> {
    role: &'a str,
    content: &'a str,
    images: Vec<String>,
}

#[derive(Deserialize)]
struct ChatResponse {
    message: ResponseMessage,
}

#[derive(Deserialize)]
struct ResponseMessage {
    content: String,
}

#[derive(Debug, Default, Clone)]
pub struct VlmContext {
    pub location: String,
    pub date: String,
    /// Named (non-`person_NN`) people recognized in this photo, left-to-right: `(display_name, "left"|"center"|"right")`.
    pub people: Vec<(String, &'static str)>,
}

impl VlmContext {
    fn build_prompt(&self) -> String {
        let mut ctx_lines = Vec::new();
        if !self.location.is_empty() {
            ctx_lines.push(format!("- Location: {}", self.location));
        }
        if !self.date.is_empty() {
            ctx_lines.push(format!("- Date taken: {}", self.date));
        }
        let has_people = !self.people.is_empty();
        if has_people {
            let formatted: Vec<String> = self
                .people
                .iter()
                .map(|(name, pos)| format!("{name} ({pos})"))
                .collect();
            ctx_lines.push(format!("- Face-recognized people (left to right): {}", formatted.join(", ")));
        }

        if ctx_lines.is_empty() {
            return BASE_PROMPT.to_string();
        }
        let people_rule = if has_people {
            "You may refer to the recognized people by name naturally when clearly visible (never guess who is holding or doing something if ambiguous)."
        } else {
            "No names of people."
        };
        format!(
            "Analyze this photograph for an image library search index.\n\
             Known metadata context:\n{}\n\
             Use the location/date context naturally when it helps identify landmarks, scenery, or setting \
             (only name specific landmarks you actually recognize visually — never invent landmarks).\n\
             Return JSON with:\n\
             - \"caption\": one concise, factual sentence (max 22 words) describing the scene, subjects, setting, and mood. {people_rule}\n\
             - \"tags\": 2 to 5 specific, concrete lowercase keyword tags (1-2 words each) for distinctive objects, activities, settings, or lighting (e.g. \"campfire\", \"bicycle\", \"playground\", \"golden hour\", \"surfboard\", \"stone path\", \"ice cream\", \"cat\"). Avoid generic filler like \"outdoor\", \"nature\", \"trees\", \"sunny\", \"people\", \"child\", \"children\", \"family\", \"friends\", \"smiling\". No hashtags, no names of people.",
            ctx_lines.join("\n")
        )
    }
}

const BASE_PROMPT: &str = "\
Analyze this photograph for an image library search index.
Return JSON with:
- \"caption\": one concise, factual sentence (max 20 words) describing the scene, subjects, setting, and mood.
- \"tags\": 2 to 5 specific, concrete lowercase keyword tags (1-2 words each) for distinctive objects, activities, settings, or lighting (e.g. \"campfire\", \"bicycle\", \"playground\", \"golden hour\", \"surfboard\", \"stone path\", \"ice cream\", \"cat\"). Avoid generic filler like \"outdoor\", \"nature\", \"trees\", \"sunny\", \"people\", \"child\", \"children\", \"family\", \"friends\", \"smiling\". No hashtags, no names of people.";

impl VlmClient {
    pub fn new(base_url: Option<String>, model: Option<String>) -> Result<Self, String> {
        let base_url = base_url
            .or_else(|| std::env::var("OLLAMA_HOST").ok().filter(|s| !s.is_empty()))
            .unwrap_or_else(|| DEFAULT_OLLAMA_URL.to_string());
        let base_url = if base_url.starts_with("http://") || base_url.starts_with("https://") {
            base_url
        } else {
            format!("http://{base_url}")
        };
        let model = model
            .or_else(|| std::env::var("OMAPICD_MODEL").ok().filter(|s| !s.is_empty()))
            .unwrap_or_else(|| DEFAULT_VLM_MODEL.to_string());
        let client = reqwest::blocking::Client::builder()
            .timeout(Duration::from_secs(120))
            .build()
            .map_err(|e| format!("vlm http client: {e}"))?;
        Ok(VlmClient { client, base_url: base_url.trim_end_matches('/').to_string(), model })
    }

    /// Check if Ollama is reachable and has `self.model` installed.
    pub fn check_available(&self) -> Result<(), String> {
        #[derive(Deserialize)]
        struct TagsResp {
            models: Vec<ModelEntry>,
        }
        #[derive(Deserialize)]
        struct ModelEntry {
            name: String,
        }
        let url = format!("{}/api/tags", self.base_url);
        let resp: TagsResp = self
            .client
            .get(&url)
            .send()
            .map_err(|e| format!("cannot reach ollama at {}: {e}", self.base_url))?
            .error_for_status()
            .map_err(|e| format!("ollama status: {e}"))?
            .json()
            .map_err(|e| format!("ollama parse: {e}"))?;
        let want = self.model.as_str();
        let found = resp
            .models
            .iter()
            .any(|m| m.name == want || m.name.strip_suffix(":latest") == Some(want));
        if !found {
            return Err(format!(
                "ollama model '{}' not pulled (run `ollama pull {}`)",
                self.model, self.model
            ));
        }
        Ok(())
    }

    pub fn describe(&self, img: &DynamicImage, ctx: &VlmContext) -> Result<VlmResult, String> {
        let resized = if img.width().max(img.height()) > MAX_VLM_EDGE {
            img.thumbnail(MAX_VLM_EDGE, MAX_VLM_EDGE)
        } else {
            img.clone()
        };
        let rgb = resized.to_rgb8();
        let mut jpeg_bytes = Vec::new();
        JpegEncoder::new_with_quality(Cursor::new(&mut jpeg_bytes), 85)
            .encode_image(&rgb)
            .map_err(|e| format!("jpeg encode for VLM: {e}"))?;
        let b64 = base64::engine::general_purpose::STANDARD.encode(&jpeg_bytes);

        let schema = serde_json::json!({
            "type": "object",
            "properties": {
                "caption": { "type": "string" },
                "tags": {
                    "type": "array",
                    "items": { "type": "string" }
                }
            },
            "required": ["caption", "tags"]
        });

        let prompt = ctx.build_prompt();
        let req = ChatRequest {
            model: &self.model,
            stream: false,
            think: false,
            format: schema,
            messages: vec![ChatMessage { role: "user", content: &prompt, images: vec![b64] }],
            options: ChatOptions { temperature: 0.2, num_predict: 256 },
        };

        let url = format!("{}/api/chat", self.base_url);
        let resp: ChatResponse = self
            .client
            .post(&url)
            .json(&req)
            .send()
            .map_err(|e| format!("ollama chat: {e}"))?
            .error_for_status()
            .map_err(|e| format!("ollama chat status: {e}"))?
            .json()
            .map_err(|e| format!("ollama chat decode: {e}"))?;

        let mut parsed: VlmResult = serde_json::from_str(resp.message.content.trim())
            .map_err(|e| format!("parse VLM JSON: {e} (got: {})", resp.message.content))?;
        parsed.caption = parsed.caption.trim().to_string();
        parsed.tags = parsed.tags.into_iter().filter_map(|t| normalize_tag(&t)).collect();
        parsed.tags.sort();
        parsed.tags.dedup();
        Ok(parsed)
    }
}
