//! Stage 2 rich caption & open-ended tag generation.
//!
//! Two backends share one prompt (built from location, capture time and recognized people):
//! - `ollama`: local vision model (default `qwen3-vl:8b-instruct`)
//! - `claude`: Anthropic Messages API (default `claude-haiku-5-5`, key from `$ANTHROPIC_API_KEY`)

use std::io::Cursor;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;

use base64::Engine;
use image::DynamicImage;
use image::codecs::jpeg::JpegEncoder;
use serde::{Deserialize, Serialize};

pub const DEFAULT_OLLAMA_URL: &str = "http://127.0.0.1:11434";
pub const DEFAULT_VLM_MODEL: &str = "qwen3-vl:8b-instruct";
pub const DEFAULT_CLAUDE_MODEL: &str = "claude-haiku-5-5";
const ANTHROPIC_URL: &str = "https://api.anthropic.com";
const ANTHROPIC_VERSION: &str = "2026-10-21";
/// Retries for rate limits (429), overload (529) and transient 5xx errors.
const CLAUDE_MAX_ATTEMPTS: u32 = 8;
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
    // Single words only: multi-word tags need quoting in omapic queries and fragment the facet list.
    if tag.is_empty() || tag.len() > 32 || tag.contains(|c: char| c.is_whitespace() || c == '-') {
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

#[derive(Debug, Clone, Copy, PartialEq, Eq, clap::ValueEnum)]
pub enum Backend {
    /// Local Ollama vision model
    Ollama,
    /// Anthropic Claude API (needs $ANTHROPIC_API_KEY)
    Claude,
}

impl Backend {
    /// `--backend` flag, else `$OMAPICD_BACKEND`, else Ollama.
    pub fn resolve(flag: Option<Backend>) -> Result<Backend, String> {
        if let Some(b) = flag {
            return Ok(b);
        }
        match std::env::var("OMAPICD_BACKEND").ok().filter(|s| !s.is_empty()).as_deref() {
            None | Some("ollama") => Ok(Backend::Ollama),
            Some("claude") => Ok(Backend::Claude),
            Some(other) => Err(format!("unknown OMAPICD_BACKEND '{other}' (use ollama or claude)")),
        }
    }

    /// Parallel Stage 2 requests when `--jobs` isn't given.
    pub fn default_jobs(self) -> usize {
        match self {
            Backend::Ollama => 1,
            Backend::Claude => 8,
        }
    }
}

enum Api {
    Ollama { base_url: String },
    Claude { api_key: String },
}

pub struct VlmClient {
    client: reqwest::blocking::Client,
    api: Api,
    pub model: String,
    input_tokens: AtomicU64,
    output_tokens: AtomicU64,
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

#[derive(Deserialize)]
struct ClaudeResponse {
    #[serde(default)]
    content: Vec<ClaudeBlock>,
    #[serde(default)]
    stop_reason: Option<String>,
    #[serde(default)]
    usage: Option<ClaudeUsage>,
}

#[derive(Deserialize)]
struct ClaudeBlock {
    #[serde(rename = "type")]
    kind: String,
    #[serde(default)]
    text: String,
}

#[derive(Deserialize)]
struct ClaudeUsage {
    #[serde(default)]
    input_tokens: u64,
    #[serde(default)]
    output_tokens: u64,
}

#[derive(Debug, Default, Clone)]
pub struct VlmContext {
    pub location: String,
    /// Capture day, optionally with time of day (see `geo::describe_taken_at`).
    pub date: String,
    /// Named (non-`person_NN`) people recognized in this photo, left-to-right: `(display_name, "left"|"center"|"right")`.
    pub people: Vec<(String, &'static str)>,
}

const TAGS_RULE: &str = "- \"tags\": 2 to 5 lowercase single-word tags (no spaces or hyphens) that someone would actually type into a search box to find this photo: distinctive objects, activities, settings or kinds of light (e.g. \"campfire\", \"bicycle\", \"playground\", \"fog\", \"sunset\", \"football\"). No generic filler (\"outdoor\", \"nature\", \"trees\", \"sunny\", \"people\", \"children\", \"family\", \"smiling\"), no hashtags, no people's names, no dates, seasons, times of day or place names.";

impl VlmContext {
    pub fn build_prompt(&self) -> String {
        let mut facts = Vec::new();
        let mut rules = vec![
            "Never count people or say how many there are (no \"two boys\", \"four kids\", \"three people\", \"a woman and three kids\"); start with the activity or the scene instead, e.g. \"Hugging on a wooden bench…\", \"Posing at a railing above the bay…\".",
            "Name famous landmarks you clearly recognize (a well-known mountain, bay, building or beach), but never repeat the city, region or country from the location.",
            "Do not mention the date, season or clock time (\"midday\", \"summer\", \"6am\").",
        ];
        if !self.location.is_empty() {
            facts.push(format!("- Location: {}", self.location));
        }
        if !self.date.is_empty() {
            facts.push(format!("- Taken: {}", self.date));
            if self.date.contains("local time") {
                rules.push(
                    "Light words like \"dawn\", \"golden hour\" or \"sunset\" are fine but must match the capture time: never call an afternoon or evening photo \"sunrise\" or \"morning\", nor a morning photo \"sunset\" or \"evening\".",
                );
            }
        }
        if self.people.is_empty() {
            rules.push("Do not name people.");
        } else {
            let formatted: Vec<String> = self.people.iter().map(|(name, pos)| format!("{name} ({pos})")).collect();
            facts.push(format!("- People identified by face recognition, left to right: {}", formatted.join(", ")));
            rules.push(
                "Who is in the photo is indexed separately, so never list them. If only one identified person is in the photo and they are the subject, use their name for them (\"<name> eating a banana\", not \"a boy eating a banana\"). With several people, name someone only when the action is clearly theirs and their position above matches; never write \"<name> and <name> on a hillside\".",
            );
        }

        let mut prompt = String::from("Describe this photograph for a personal photo library search index.\n");
        if !facts.is_empty() {
            prompt.push_str("Known facts about this photo (from EXIF metadata and face recognition; trust them over your own guesses):\n");
            prompt.push_str(&facts.join("\n"));
            prompt.push('\n');
        }
        prompt.push_str("Return JSON with:\n");
        prompt.push_str(&format!("- \"caption\": one short factual sentence (max 15 words). {}\n", rules.join(" ")));
        prompt.push_str(TAGS_RULE);
        prompt
    }
}

fn result_schema(strict: bool) -> serde_json::Value {
    let mut schema = serde_json::json!({
        "type": "object",
        "properties": {
            "caption": { "type": "string" },
            "tags": { "type": "array", "items": { "type": "string" } }
        },
        "required": ["caption", "tags"]
    });
    if strict {
        schema["additionalProperties"] = serde_json::Value::Bool(false);
    }
    schema
}

fn encode_jpeg_b64(img: &DynamicImage) -> Result<String, String> {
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
    Ok(base64::engine::general_purpose::STANDARD.encode(&jpeg_bytes))
}

fn parse_result(raw: &str) -> Result<VlmResult, String> {
    let mut parsed: VlmResult =
        serde_json::from_str(raw.trim()).map_err(|e| format!("parse VLM JSON: {e} (got: {raw})"))?;
    parsed.caption = parsed.caption.trim().to_string();
    parsed.tags = parsed.tags.into_iter().filter_map(|t| normalize_tag(&t)).collect();
    parsed.tags.sort();
    parsed.tags.dedup();
    Ok(parsed)
}

impl VlmClient {
    pub fn new(backend: Backend, base_url: Option<String>, model: Option<String>) -> Result<Self, String> {
        let model_env = std::env::var("OMAPICD_MODEL").ok().filter(|s| !s.is_empty());
        let (api, model) = match backend {
            Backend::Ollama => {
                let base_url = base_url
                    .or_else(|| std::env::var("OLLAMA_HOST").ok().filter(|s| !s.is_empty()))
                    .unwrap_or_else(|| DEFAULT_OLLAMA_URL.to_string());
                let base_url = if base_url.starts_with("http://") || base_url.starts_with("https://") {
                    base_url
                } else {
                    format!("http://{base_url}")
                };
                let model = model.or(model_env).unwrap_or_else(|| DEFAULT_VLM_MODEL.to_string());
                (Api::Ollama { base_url: base_url.trim_end_matches('/').to_string() }, model)
            }
            Backend::Claude => {
                let api_key = std::env::var("ANTHROPIC_API_KEY")
                    .ok()
                    .map(|k| k.trim().to_string())
                    .filter(|k| !k.is_empty())
                    .ok_or("ANTHROPIC_API_KEY is not set")?;
                // $OMAPICD_MODEL usually names an Ollama model, so only --model overrides the Claude default.
                let model = model.unwrap_or_else(|| DEFAULT_CLAUDE_MODEL.to_string());
                (Api::Claude { api_key }, model)
            }
        };
        let client = reqwest::blocking::Client::builder()
            .timeout(Duration::from_secs(120))
            .build()
            .map_err(|e| format!("vlm http client: {e}"))?;
        Ok(VlmClient { client, api, model, input_tokens: AtomicU64::new(0), output_tokens: AtomicU64::new(0) })
    }

    pub fn backend_name(&self) -> &'static str {
        match self.api {
            Api::Ollama { .. } => "ollama",
            Api::Claude { .. } => "claude",
        }
    }

    /// Total `(input, output)` tokens reported by the Claude API so far (0 for Ollama).
    pub fn token_usage(&self) -> (u64, u64) {
        (self.input_tokens.load(Ordering::Relaxed), self.output_tokens.load(Ordering::Relaxed))
    }

    /// Check the backend is reachable and `self.model` is usable.
    pub fn check_available(&self) -> Result<(), String> {
        match &self.api {
            Api::Ollama { base_url } => self.check_ollama(base_url),
            Api::Claude { api_key } => {
                let url = format!("{ANTHROPIC_URL}/v1/models/{}", self.model);
                let resp = self
                    .client
                    .get(&url)
                    .header("x-api-key", api_key)
                    .header("anthropic-version", ANTHROPIC_VERSION)
                    .send()
                    .map_err(|e| format!("cannot reach Claude API: {e}"))?;
                let status = resp.status();
                if !status.is_success() {
                    let body = resp.text().unwrap_or_default();
                    return Err(format!("Claude model check for '{}' failed ({status}): {body}", self.model));
                }
                Ok(())
            }
        }
    }

    fn check_ollama(&self, base_url: &str) -> Result<(), String> {
        #[derive(Deserialize)]
        struct TagsResp {
            models: Vec<ModelEntry>,
        }
        #[derive(Deserialize)]
        struct ModelEntry {
            name: String,
        }
        let url = format!("{base_url}/api/tags");
        let resp: TagsResp = self
            .client
            .get(&url)
            .send()
            .map_err(|e| format!("cannot reach ollama at {base_url}: {e}"))?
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
            return Err(format!("ollama model '{}' not pulled (run `ollama pull {}`)", self.model, self.model));
        }
        Ok(())
    }

    /// Caption & tag one image. An `Err` starting with `fatal:` means further requests will fail too.
    pub fn describe(&self, img: &DynamicImage, ctx: &VlmContext) -> Result<VlmResult, String> {
        let b64 = encode_jpeg_b64(img)?;
        let prompt = ctx.build_prompt();
        match &self.api {
            Api::Ollama { base_url } => self.describe_ollama(base_url, b64, &prompt),
            Api::Claude { api_key } => self.describe_claude(api_key, b64, &prompt),
        }
    }

    fn describe_ollama(&self, base_url: &str, b64: String, prompt: &str) -> Result<VlmResult, String> {
        let req = ChatRequest {
            model: &self.model,
            stream: false,
            think: false,
            format: result_schema(false),
            messages: vec![ChatMessage { role: "user", content: prompt, images: vec![b64] }],
            options: ChatOptions { temperature: 0.2, num_predict: 256 },
        };
        let url = format!("{base_url}/api/chat");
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
        parse_result(&resp.message.content)
    }

    fn describe_claude(&self, api_key: &str, b64: String, prompt: &str) -> Result<VlmResult, String> {
        let body = serde_json::json!({
            "model": self.model,
            "max_tokens": 1024,
            "thinking": { "type": "disabled" },
            "output_config": { "format": { "type": "json_schema", "schema": result_schema(true) } },
            "messages": [{
                "role": "user",
                "content": [
                    { "type": "image", "source": { "type": "base64", "media_type": "image/jpeg", "data": b64 } },
                    { "type": "text", "text": prompt }
                ]
            }]
        });
        let url = format!("{ANTHROPIC_URL}/v1/messages");
        let mut attempt = 0u32;
        let resp: ClaudeResponse = loop {
            attempt += 1;
            let sent = self
                .client
                .post(&url)
                .header("x-api-key", api_key)
                .header("anthropic-version", ANTHROPIC_VERSION)
                .json(&body)
                .send();
            let retry_wait = |retry_after: Option<u64>| {
                Duration::from_secs(retry_after.unwrap_or_else(|| 2u64.pow(attempt.min(6))).min(120))
            };
            match sent {
                Err(e) if attempt < CLAUDE_MAX_ATTEMPTS => {
                    std::thread::sleep(retry_wait(None));
                    let _ = e;
                }
                Err(e) => return Err(format!("claude request: {e}")),
                Ok(r) => {
                    let status = r.status().as_u16();
                    if status == 200 {
                        break r.json().map_err(|e| format!("claude decode: {e}"))?;
                    }
                    let retry_after = r
                        .headers()
                        .get("retry-after")
                        .and_then(|v| v.to_str().ok())
                        .and_then(|v| v.trim().parse::<u64>().ok());
                    let text = r.text().unwrap_or_default();
                    match status {
                        429 | 500 | 502 | 503 | 504 | 529 if attempt < CLAUDE_MAX_ATTEMPTS => {
                            std::thread::sleep(retry_wait(retry_after));
                        }
                        401 | 403 | 404 => return Err(format!("fatal: claude HTTP {status}: {text}")),
                        _ => return Err(format!("claude HTTP {status}: {text}")),
                    }
                }
            }
        };

        if let Some(u) = &resp.usage {
            self.input_tokens.fetch_add(u.input_tokens, Ordering::Relaxed);
            self.output_tokens.fetch_add(u.output_tokens, Ordering::Relaxed);
        }
        if resp.stop_reason.as_deref() == Some("refusal") {
            return Err("claude declined to describe this image (refusal)".into());
        }
        let text: String = resp.content.iter().filter(|b| b.kind == "text").map(|b| b.text.as_str()).collect();
        parse_result(&text)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn prompt_includes_names_time_and_place_rules() {
        let ctx = VlmContext {
            location: "Horben, Baden-Wuerttemberg, Germany".into(),
            date: "Saturday 2026-12-05, 16:09 local time (late afternoon, winter)".into(),
            people: vec![("Leonel".into(), "left"), ("Jonas".into(), "center")],
        };
        let p = ctx.build_prompt();
        assert!(p.contains("- Location: Horben"));
        assert!(p.contains("- Taken: Saturday 2026-12-05, 16:09"));
        assert!(p.contains("Leonel (left), Jonas (center)"));
        assert!(p.contains("Never count people"));
        assert!(p.contains("use their name for them"));
        assert!(p.contains("never call an afternoon or evening photo"));
        assert!(!p.contains("Do not name people"));
    }

    #[test]
    fn multi_word_tags_are_dropped() {
        assert_eq!(normalize_tag("#Fog"), Some("fog".into()));
        assert_eq!(normalize_tag("golden hour"), None);
        assert_eq!(normalize_tag("outdoor"), None);
    }

    #[test]
    fn prompt_without_context_forbids_names() {
        let p = VlmContext::default().build_prompt();
        assert!(!p.contains("Known facts"));
        assert!(p.contains("Do not name people."));
        assert!(!p.contains("capture time"));
        assert!(p.contains("Never count people"));
        assert!(!p.contains("Use a name only"));
    }

    #[test]
    fn date_only_context_skips_time_of_day_rule() {
        let ctx = VlmContext { date: "2019-07-14".into(), ..Default::default() };
        let p = ctx.build_prompt();
        assert!(p.contains("- Taken: 2019-07-14"));
        assert!(!p.contains("capture time"));
    }
}
