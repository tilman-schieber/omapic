//! `omapicd maps pull`: download Natural Earth (public domain) base map layers once and convert
//! them to a compact binary format the omapic map view reads without a JSON parser.
//!
//! Ring layers (`*.rings`): magic `OMRINGS1`, u32 ring count, then per ring:
//! u32 point count, f32 min_lon, min_lat, max_lon, max_lat, then (f32 lon, f32 lat) points.
//! All little-endian. Places (`places.tsv`): `name \t lon \t lat \t scalerank` per line.

use std::path::{Path, PathBuf};

use serde_json::Value;

const BASE: &str = "https://raw.githubusercontent.com/nvkelso/natural-earth-vector/master/geojson";

/// (Natural Earth layer, output file)
const RING_LAYERS: &[(&str, &str)] = &[
    ("ne_50m_land", "land50.rings"),
    ("ne_10m_land", "land10.rings"),
    ("ne_50m_lakes", "lakes50.rings"),
    ("ne_10m_lakes", "lakes10.rings"),
    ("ne_50m_admin_0_boundary_lines_land", "borders50.rings"),
    ("ne_10m_admin_0_boundary_lines_land", "borders10.rings"),
];
const PLACES_LAYER: &str = "ne_10m_populated_places_simple";

/// `$XDG_DATA_HOME/omapic/maps` (default `~/.local/share/omapic/maps`).
pub fn maps_dir() -> PathBuf {
    let data = std::env::var_os("XDG_DATA_HOME")
        .filter(|v| !v.is_empty())
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from(std::env::var_os("HOME").unwrap_or_default()).join(".local/share"));
    data.join("omapic").join("maps")
}

pub fn pull(force: bool) -> Result<(), String> {
    let dir = maps_dir();
    std::fs::create_dir_all(&dir).map_err(|e| format!("create {}: {e}", dir.display()))?;
    let client = reqwest::blocking::Client::builder()
        .timeout(std::time::Duration::from_secs(300))
        .user_agent("omapicd")
        .build()
        .map_err(|e| e.to_string())?;
    for (layer, file) in RING_LAYERS {
        let dest = dir.join(file);
        if dest.exists() && !force {
            println!("  ✓ {file} (present)");
            continue;
        }
        let json = fetch(&client, layer)?;
        let rings = rings_from_geojson(&json);
        let points: usize = rings.iter().map(Vec::len).sum();
        write_atomic(&dest, &encode_rings(&rings))?;
        println!("  ✓ {file}: {} rings, {points} points", rings.len());
    }
    let dest = dir.join("places.tsv");
    if !dest.exists() || force {
        let json = fetch(&client, PLACES_LAYER)?;
        let tsv = places_from_geojson(&json);
        write_atomic(&dest, tsv.as_bytes())?;
        println!("  ✓ places.tsv: {} places", tsv.lines().count());
    } else {
        println!("  ✓ places.tsv (present)");
    }
    println!("Map data in {}", dir.display());
    Ok(())
}

fn fetch(client: &reqwest::blocking::Client, layer: &str) -> Result<Value, String> {
    let url = format!("{BASE}/{layer}.geojson");
    eprintln!("  ↓ {layer}");
    let bytes = client
        .get(&url)
        .send()
        .and_then(|r| r.error_for_status())
        .and_then(|r| r.bytes())
        .map_err(|e| format!("GET {url}: {e}"))?;
    serde_json::from_slice(&bytes).map_err(|e| format!("{layer}: {e}"))
}

fn write_atomic(dest: &Path, bytes: &[u8]) -> Result<(), String> {
    let tmp = dest.with_extension("tmp");
    std::fs::write(&tmp, bytes).map_err(|e| format!("write {}: {e}", tmp.display()))?;
    std::fs::rename(&tmp, dest).map_err(|e| format!("rename {}: {e}", dest.display()))
}

type Ring = Vec<(f32, f32)>;

fn ring_of(coords: &Value) -> Option<Ring> {
    let ring: Ring = coords
        .as_array()?
        .iter()
        .filter_map(|p| Some((p.get(0)?.as_f64()? as f32, p.get(1)?.as_f64()? as f32)))
        .collect();
    (ring.len() >= 2).then_some(ring)
}

/// Every polygon ring (outer and holes) and line string of every feature.
fn rings_from_geojson(json: &Value) -> Vec<Ring> {
    let mut out = Vec::new();
    for feature in json["features"].as_array().into_iter().flatten() {
        let geometry = &feature["geometry"];
        let coords = &geometry["coordinates"];
        match geometry["type"].as_str() {
            Some("Polygon") | Some("MultiLineString") => {
                out.extend(coords.as_array().into_iter().flatten().filter_map(ring_of));
            }
            Some("MultiPolygon") => {
                for polygon in coords.as_array().into_iter().flatten() {
                    out.extend(polygon.as_array().into_iter().flatten().filter_map(ring_of));
                }
            }
            Some("LineString") => out.extend(ring_of(coords)),
            _ => {}
        }
    }
    out
}

fn encode_rings(rings: &[Ring]) -> Vec<u8> {
    let mut out = Vec::with_capacity(16 + rings.iter().map(|r| 20 + r.len() * 8).sum::<usize>());
    out.extend_from_slice(b"OMRINGS1");
    out.extend_from_slice(&(rings.len() as u32).to_le_bytes());
    for ring in rings {
        let (mut x0, mut y0, mut x1, mut y1) = (f32::MAX, f32::MAX, f32::MIN, f32::MIN);
        for &(x, y) in ring {
            (x0, y0, x1, y1) = (x0.min(x), y0.min(y), x1.max(x), y1.max(y));
        }
        out.extend_from_slice(&(ring.len() as u32).to_le_bytes());
        for v in [x0, y0, x1, y1] {
            out.extend_from_slice(&v.to_le_bytes());
        }
        for &(x, y) in ring {
            out.extend_from_slice(&x.to_le_bytes());
            out.extend_from_slice(&y.to_le_bytes());
        }
    }
    out
}

fn places_from_geojson(json: &Value) -> String {
    let mut out = String::new();
    for feature in json["features"].as_array().into_iter().flatten() {
        let props = &feature["properties"];
        let coords = &feature["geometry"]["coordinates"];
        let (Some(name), Some(lon), Some(lat)) =
            (props["name"].as_str(), coords.get(0).and_then(Value::as_f64), coords.get(1).and_then(Value::as_f64))
        else {
            continue;
        };
        let rank = props["scalerank"].as_i64().or_else(|| props["scalerank"].as_f64().map(|v| v as i64)).unwrap_or(10);
        let name = name.replace(['\t', '\n'], " ");
        out.push_str(&format!("{name}\t{lon:.4}\t{lat:.4}\t{rank}\n"));
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn converts_polygons_lines_and_places() {
        let json: Value = serde_json::from_str(
            r#"{"features":[
              {"geometry":{"type":"Polygon","coordinates":[[[0,0],[1,0],[1,1],[0,0]],[[0.2,0.2],[0.3,0.2],[0.2,0.3]]]}},
              {"geometry":{"type":"MultiPolygon","coordinates":[[[[5,5],[6,5],[6,6]]]]}},
              {"geometry":{"type":"LineString","coordinates":[[10,10],[11,12]]}}
            ]}"#,
        )
        .unwrap();
        let rings = rings_from_geojson(&json);
        assert_eq!(rings.len(), 4);
        let bytes = encode_rings(&rings);
        assert_eq!(&bytes[..8], b"OMRINGS1");
        assert_eq!(u32::from_le_bytes(bytes[8..12].try_into().unwrap()), 4);
        let places: Value = serde_json::from_str(
            r#"{"features":[{"properties":{"name":"Berlin","scalerank":0},"geometry":{"type":"Point","coordinates":[13.4,52.52]}}]}"#,
        )
        .unwrap();
        assert_eq!(places_from_geojson(&places), "Berlin\t13.4000\t52.5200\t0\n");
    }
}
