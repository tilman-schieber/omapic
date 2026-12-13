//! Rule tags: fixed, deterministic tags derived from EXIF camera data, the file path and a
//! pixel colorfulness check (`#bw`, `#fujifilm`, `#phone`, `#analogue`, film stocks …).
//!
//! Rules live in an editable TOML file (`~/.config/omapic/tag-rules.toml`, created from
//! `default_tag_rules.toml` on first use). They are applied during Stage 1 for new photos and
//! re-applied to the whole library with `omapicd rules apply`. Stored as `image_tags.source = 'rule'`.

use std::path::{Path, PathBuf};

use image::DynamicImage;
use regex::{Regex, RegexBuilder};
use serde::Deserialize;

use crate::geo::CameraInfo;

pub const DEFAULT_RULES: &str = include_str!("default_tag_rules.toml");

/// Photos below this colorfulness count as black & white. Real monochrome scores 0;
/// the least colourful colour photos in a 44k library scored ≥ 3.
pub const BW_MAX_COLORFULNESS: f32 = 2.0;

/// What rules can match on for one photo.
#[derive(Debug, Default, Clone)]
pub struct PhotoFacts {
    pub path: String,
    pub camera: CameraInfo,
    /// `None` until the pixels have been measured; `bw` conditions then don't match.
    pub colorfulness: Option<f32>,
}

#[derive(Deserialize)]
struct RuleFile {
    #[serde(default, rename = "rule")]
    rules: Vec<RawRule>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct RawRule {
    tags: Vec<String>,
    make: Option<String>,
    model: Option<String>,
    lens: Option<String>,
    path: Option<String>,
    bw: Option<bool>,
}

struct Rule {
    tags: Vec<String>,
    make: Option<Regex>,
    model: Option<Regex>,
    lens: Option<Regex>,
    path: Option<Regex>,
    bw: Option<bool>,
}

pub struct RuleSet {
    rules: Vec<Rule>,
    pub source: String,
}

/// `$XDG_CONFIG_HOME/omapic/tag-rules.toml` (default `~/.config/omapic/tag-rules.toml`).
pub fn config_path() -> PathBuf {
    let base = std::env::var_os("XDG_CONFIG_HOME")
        .filter(|v| !v.is_empty())
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from(std::env::var_os("HOME").unwrap_or_default()).join(".config"));
    base.join("omapic").join("tag-rules.toml")
}

impl RuleSet {
    /// Load the user's rule file, writing the default one first if it doesn't exist yet.
    pub fn load_or_init() -> Result<Self, String> {
        let path = config_path();
        if !path.exists() {
            if let Some(dir) = path.parent() {
                std::fs::create_dir_all(dir).map_err(|e| format!("create {}: {e}", dir.display()))?;
            }
            std::fs::write(&path, DEFAULT_RULES).map_err(|e| format!("write {}: {e}", path.display()))?;
            eprintln!("Created default tag rules at {}", path.display());
        }
        let text = std::fs::read_to_string(&path).map_err(|e| format!("read {}: {e}", path.display()))?;
        Self::parse(&text, &path.display().to_string())
    }

    pub fn parse(text: &str, source: &str) -> Result<Self, String> {
        let file: RuleFile = toml::from_str(text).map_err(|e| format!("{source}: {e}"))?;
        let re = |field: &str, pattern: &Option<String>, i: usize| -> Result<Option<Regex>, String> {
            pattern
                .as_deref()
                .map(|p| {
                    RegexBuilder::new(p)
                        .case_insensitive(true)
                        .build()
                        .map_err(|e| format!("{source}: rule {} `{field}`: {e}", i + 1))
                })
                .transpose()
        };
        let mut rules = Vec::with_capacity(file.rules.len());
        for (i, raw) in file.rules.into_iter().enumerate() {
            let mut tags = Vec::new();
            for t in &raw.tags {
                let tag = t.trim().trim_start_matches('#').to_lowercase();
                if tag.is_empty() || tag.contains(|c: char| c.is_whitespace() || c == '-') {
                    return Err(format!("{source}: rule {}: tag {t:?} must be a single word", i + 1));
                }
                tags.push(tag);
            }
            if tags.is_empty() {
                return Err(format!("{source}: rule {} has no tags", i + 1));
            }
            let rule = Rule {
                tags,
                make: re("make", &raw.make, i)?,
                model: re("model", &raw.model, i)?,
                lens: re("lens", &raw.lens, i)?,
                path: re("path", &raw.path, i)?,
                bw: raw.bw,
            };
            if rule.make.is_none() && rule.model.is_none() && rule.lens.is_none() && rule.path.is_none() && rule.bw.is_none() {
                return Err(format!("{source}: rule {} has no condition and would tag every photo", i + 1));
            }
            rules.push(rule);
        }
        Ok(RuleSet { rules, source: source.to_string() })
    }

    pub fn len(&self) -> usize {
        self.rules.len()
    }

    /// Whether any rule looks at pixels (so colorfulness must be measured).
    pub fn needs_colorfulness(&self) -> bool {
        self.rules.iter().any(|r| r.bw.is_some())
    }

    /// Sorted, deduplicated tags of every rule matching `facts`.
    pub fn tags_for(&self, facts: &PhotoFacts) -> Vec<String> {
        let matches = |re: &Option<Regex>, value: &str| re.as_ref().is_none_or(|re| re.is_match(value));
        let mut out: Vec<String> = self
            .rules
            .iter()
            .filter(|r| {
                matches(&r.make, &facts.camera.make)
                    && matches(&r.model, &facts.camera.model)
                    && matches(&r.lens, &facts.camera.lens)
                    && matches(&r.path, &facts.path)
                    && r.bw.is_none_or(|want| facts.colorfulness.is_some_and(|c| (c < BW_MAX_COLORFULNESS) == want))
            })
            .flat_map(|r| r.tags.iter().cloned())
            .collect();
        out.sort();
        out.dedup();
        out
    }
}

/// Hasler–Süsstrunk colorfulness on a small thumbnail: 0 for pure greyscale, ~30–70 for typical colour photos.
pub fn colorfulness(img: &DynamicImage) -> f32 {
    let small = img.thumbnail(128, 128).to_rgb8();
    let n = (small.width() * small.height()).max(1) as f64;
    let (mut s_rg, mut s_yb, mut q_rg, mut q_yb) = (0f64, 0f64, 0f64, 0f64);
    for p in small.pixels() {
        let (r, g, b) = (p[0] as f64, p[1] as f64, p[2] as f64);
        let rg = r - g;
        let yb = 0.5 * (r + g) - b;
        s_rg += rg;
        s_yb += yb;
        q_rg += rg * rg;
        q_yb += yb * yb;
    }
    let (m_rg, m_yb) = (s_rg / n, s_yb / n);
    let var_rg = (q_rg / n - m_rg * m_rg).max(0.0);
    let var_yb = (q_yb / n - m_yb * m_yb).max(0.0);
    ((var_rg + var_yb).sqrt() + 0.3 * (m_rg * m_rg + m_yb * m_yb).sqrt()) as f32
}

/// Gather the non-pixel facts for `path` (EXIF camera + path).
pub fn facts_for(path: &Path, colorfulness: Option<f32>) -> PhotoFacts {
    PhotoFacts { path: path.to_string_lossy().into_owned(), camera: crate::geo::read_camera(path), colorfulness }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn facts(path: &str, make: &str, model: &str, color: Option<f32>) -> PhotoFacts {
        PhotoFacts {
            path: path.into(),
            camera: CameraInfo { make: make.into(), model: model.into(), lens: String::new() },
            colorfulness: color,
        }
    }

    #[test]
    fn default_rules_parse_and_match() {
        let rules = RuleSet::parse(DEFAULT_RULES, "default").unwrap();
        assert!(rules.needs_colorfulness());
        assert_eq!(
            rules.tags_for(&facts("/p/2024/x_fuji_DSCF1.jpg", "FUJIFILM", "X-T30", Some(45.0))),
            ["camera", "fujifilm"]
        );
        assert_eq!(rules.tags_for(&facts("/p/x.jpg", "FUJIFILM", "X-T30", Some(0.0))), ["bw", "camera", "fujifilm"]);
        assert_eq!(rules.tags_for(&facts("/p/x.jpg", "Apple", "iPhone 13 Pro", None)), ["iphone", "phone"]);
        assert_eq!(
            rules.tags_for(&facts(
                "/Bilder/2017/2017-08 Analog Flexaret HP5/201708_analog_flexaret_hp5_01.jpg",
                "NORITSU KOKI",
                "EZ Controller",
                Some(0.0)
            )),
            ["analogue", "bw", "flexaret", "hp5", "mediumformat", "scan"]
        );
        assert_eq!(
            rules.tags_for(&facts("/Bilder/2017/2017-09 Analog 35mm TriX/a.jpg", "", "", Some(0.0))),
            ["35mm", "analogue", "bw", "trix"]
        );
        assert_eq!(
            rules.tags_for(&facts("/Bilder/2021/2021-03 Analog 35mm 400T/a.jpg", "", "", Some(0.0))),
            ["35mm", "analogue", "bw", "tmax400"]
        );
        // Lab scanner make must not count as a Fujifilm camera.
        assert_eq!(rules.tags_for(&facts("/p/scan.jpg", "FUJI PHOTO FILM CO., LTD.", "SP-3000", Some(30.0))), ["analogue", "scan"]);
        // Unknown colorfulness: no bw guess.
        assert!(!rules.tags_for(&facts("/p/x.jpg", "", "", None)).contains(&"bw".to_string()));
    }

    #[test]
    fn rejects_bad_rules() {
        assert!(RuleSet::parse("[[rule]]\ntags = [\"golden hour\"]\nmake = \"x\"", "t").is_err());
        assert!(RuleSet::parse("[[rule]]\ntags = [\"x\"]", "t").is_err());
        assert!(RuleSet::parse("[[rule]]\ntags = [\"x\"]\nmake = \"(\"", "t").is_err());
        assert!(RuleSet::parse("[[rule]]\ntags = [\"x\"]\nmaker = \"Sony\"", "t").is_err());
    }

    #[test]
    fn colorfulness_separates_grey_from_colour() {
        let grey = DynamicImage::ImageRgb8(image::RgbImage::from_fn(64, 64, |x, y| {
            let v = ((x + y) * 2) as u8;
            image::Rgb([v, v, v])
        }));
        let colour = DynamicImage::ImageRgb8(image::RgbImage::from_fn(64, 64, |x, _| {
            if x < 32 { image::Rgb([200, 40, 40]) } else { image::Rgb([40, 60, 200]) }
        }));
        assert!(colorfulness(&grey) < BW_MAX_COLORFULNESS);
        assert!(colorfulness(&colour) > 30.0);
    }
}
