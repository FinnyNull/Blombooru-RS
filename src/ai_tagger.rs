//! Local ONNX AI tagger (P5) plus the external HTTP tagger client.
//!
//! Ports upstream `backend/app/services/wd_tagger/*` semantics: model
//! registry, label parsing (CSV / PixAI JSON / Camie JSON / TXT), WD14 /
//! EVA02 / PixAI preprocessing, threshold + category extraction, multi-frame
//! aggregation, blacklists, custom-model management, HF-cache downloads and
//! the persistent background-job files under `data/ai_tagger_jobs/`.
//!
//! Inference runs through the `ort` crate with `load-dynamic`: the binary
//! does not link ONNX Runtime. The runtime libraries are downloaded on
//! demand into `data/cuda-libs/` from Admin -> AI Tagger (pinned PyPI
//! wheels, see the CUDA runtime section); `LD_LIBRARY_PATH` in the image
//! already points there, and the process re-execs once after the first
//! install so the loader sees the directories. When
//! `BLOMBOORU_WD_TAGGER_DEVICE=cuda` the CUDA execution provider is required
//! and its absence is a hard error — never a silent CPU fallback.

use serde::{Deserialize, Serialize};
use serde_json::{json, Map, Value};
use sha2::{Digest, Sha256};
use sqlx::PgPool;
use std::collections::{HashMap, HashSet};
use std::io::{Cursor, Read, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, OnceLock, Weak};
use std::time::Instant;

// ---------------------------------------------------------------------------
// Registry (upstream registry.py)
// ---------------------------------------------------------------------------

pub const DEFAULT_MODEL_NAME: &str = "wd-eva02-large-tagger-v3";
pub const CUSTOM_MODEL_PREFIX: &str = "custom:";
pub const MODEL_FILENAME: &str = "model.onnx";
pub const LABEL_FILENAME: &str = "selected_tags.csv";

pub const AVAILABLE_MODELS: &[(&str, &str)] = &[
    (
        "pixai-tagger-v1.0",
        "Mexes/pixai-tagger-v1.0-onnx-fp32-fp16-int8",
    ),
    (
        "wd-eva02-large-tagger-v3",
        "SmilingWolf/wd-eva02-large-tagger-v3",
    ),
    (
        "wd-vit-large-tagger-v3",
        "SmilingWolf/wd-vit-large-tagger-v3",
    ),
    ("wd-swinv2-tagger-v3", "SmilingWolf/wd-swinv2-tagger-v3"),
    ("wd-convnext-tagger-v3", "SmilingWolf/wd-convnext-tagger-v3"),
    ("wd-vit-tagger-v3", "SmilingWolf/wd-vit-tagger-v3"),
];

const LEGACY_MODEL_VARIANTS: &[(&str, &[&str])] = &[(
    "pixai-tagger-v1.0",
    &[
        "noaione/pixai-tagger-v1.0-onnx",
        "A1yCE/pixai-tagger-v1.0-onnx-fp16",
    ],
)];

fn repo_spec(repo_id: &str) -> Option<(&'static [&'static str], &'static str, &'static str, u64)> {
    match repo_id {
        "Mexes/pixai-tagger-v1.0-onnx-fp32-fp16-int8" => Some((
            &["model_fp16.onnx", "selected_tags.csv"],
            "model_fp16.onnx",
            "selected_tags.csv",
            992_916_002,
        )),
        "noaione/pixai-tagger-v1.0-onnx" => Some((
            &["model.onnx", "model.onnx.data", "tags.json"],
            "model.onnx",
            "tags.json",
            (1980.0 * 1024.0 * 1024.0) as u64,
        )),
        "A1yCE/pixai-tagger-v1.0-onnx-fp16" => Some((
            &["model.onnx", "tags.json"],
            "model.onnx",
            "tags.json",
            (935.4 * 1024.0 * 1024.0) as u64,
        )),
        _ => None,
    }
}

fn repo_files(repo_id: &str) -> (Vec<&'static str>, &'static str, &'static str) {
    match repo_spec(repo_id) {
        Some((files, mf, lf, _)) => (files.to_vec(), mf, lf),
        None => (
            vec![MODEL_FILENAME, LABEL_FILENAME],
            MODEL_FILENAME,
            LABEL_FILENAME,
        ),
    }
}

fn speed_rank(model: &str) -> i64 {
    match model {
        "wd-vit-tagger-v3" => 1,
        "wd-convnext-tagger-v3" => 2,
        "wd-swinv2-tagger-v3" => 3,
        "wd-eva02-large-tagger-v3" => 4,
        "wd-vit-large-tagger-v3" => 5,
        "pixai-tagger-v1.0" => 6,
        _ => 99,
    }
}

fn accuracy_rank(model: &str) -> i64 {
    match model {
        "pixai-tagger-v1.0" => 1,
        "wd-eva02-large-tagger-v3" => 2,
        "wd-vit-large-tagger-v3" => 3,
        "wd-swinv2-tagger-v3" => 4,
        "wd-convnext-tagger-v3" => 5,
        "wd-vit-tagger-v3" => 6,
        _ => 99,
    }
}

fn optimal_batch_size(model: &str) -> i64 {
    match model {
        "pixai-tagger-v1.0" | "wd-convnext-tagger-v3" => 1,
        "wd-eva02-large-tagger-v3" => 2,
        "wd-vit-large-tagger-v3" => 5,
        "wd-vit-tagger-v3" => 10,
        "wd-swinv2-tagger-v3" => 15,
        _ => 4,
    }
}

fn download_size_bytes(model: &str, repo_id: &str) -> u64 {
    if let Some((_, _, _, sz)) = repo_spec(repo_id) {
        return sz;
    }
    let mb = match model {
        "wd-vit-tagger-v3" => 379.3,
        "wd-convnext-tagger-v3" => 375.3,
        "wd-swinv2-tagger-v3" => 445.3,
        "wd-eva02-large-tagger-v3" => 850.3,
        "wd-vit-large-tagger-v3" => 1200.3,
        "pixai-tagger-v1.0" => 946.8,
        _ => 500.0,
    };
    (mb * 1024.0 * 1024.0) as u64
}

pub fn builtin_repo(model: &str) -> Option<&'static str> {
    AVAILABLE_MODELS
        .iter()
        .find(|(n, _)| *n == model)
        .map(|(_, r)| *r)
}

pub fn is_custom_model_id(model: &str) -> bool {
    model.starts_with(CUSTOM_MODEL_PREFIX)
}

/// Directory context resolved from settings by the caller.
#[derive(Debug, Clone)]
pub struct TaggerCtx {
    pub models_dir: PathBuf,
    pub custom_models_dir: PathBuf,
    pub data_dir: PathBuf,
}

impl TaggerCtx {
    pub fn custom_models_json(&self) -> PathBuf {
        self.data_dir.join("custom_models.json")
    }
}

// ---------------------------------------------------------------------------
// Model inference config (upstream ModelInferenceConfig + clamps)
// ---------------------------------------------------------------------------

pub const VALID_INPUT_LAYOUTS: &[&str] = &["auto", "nhwc", "nchw"];
pub const VALID_COLOR_SPACES: &[&str] = &["bgr", "rgb"];
pub const VALID_RESIZE_MODES: &[&str] = &["pad_white", "pad_black", "stretch"];
pub const VALID_INTERPOLATIONS: &[&str] = &["bicubic", "bilinear", "lanczos"];
pub const VALID_NORMALIZATIONS: &[&str] = &[
    "none_255",
    "zero_to_one",
    "minus_one_to_one",
    "imagenet",
    "custom",
];
pub const VALID_OUTPUT_ACTIVATIONS: &[&str] = &["auto", "sigmoid", "none"];

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ModelInferenceConfig {
    pub batch_size: i64,
    pub temperature: f64,
    pub input_size: i64,
    pub input_layout: String,
    pub color_space: String,
    pub resize_mode: String,
    pub interpolation: String,
    pub normalization: String,
    pub norm_mean: [f64; 3],
    pub norm_std: [f64; 3],
    pub output_activation: String,
    pub output_index: i64,
}

impl Default for ModelInferenceConfig {
    fn default() -> Self {
        ModelInferenceConfig {
            batch_size: 1,
            temperature: 1.0,
            input_size: 448,
            input_layout: "nhwc".into(),
            color_space: "bgr".into(),
            resize_mode: "pad_white".into(),
            interpolation: "bicubic".into(),
            normalization: "none_255".into(),
            norm_mean: [0.5, 0.5, 0.5],
            norm_std: [0.5, 0.5, 0.5],
            output_activation: "none".into(),
            output_index: 0,
        }
    }
}

impl ModelInferenceConfig {
    pub fn to_value(&self) -> Value {
        serde_json::to_value(self).unwrap_or_else(|_| json!({}))
    }
}

fn clamp_int(v: Option<&Value>, low: i64, high: i64, default: i64) -> i64 {
    let parsed = v.and_then(|x| {
        if x.is_boolean() {
            None
        } else {
            x.as_f64().map(|f| f.round() as i64)
        }
    });
    parsed.unwrap_or(default).clamp(low, high)
}

fn clamp_float(v: Option<&Value>, low: f64, high: f64, default: f64) -> f64 {
    let parsed = v.and_then(|x| {
        if x.is_boolean() {
            None
        } else {
            x.as_f64().filter(|f| f.is_finite())
        }
    });
    parsed.unwrap_or(default).clamp(low, high)
}

fn clamp_vec3(v: Option<&Value>, low: f64, high: f64, default: [f64; 3]) -> [f64; 3] {
    if let Some(arr) = v.and_then(Value::as_array) {
        if arr.len() == 3 {
            return [
                clamp_float(Some(&arr[0]), low, high, default[0]),
                clamp_float(Some(&arr[1]), low, high, default[1]),
                clamp_float(Some(&arr[2]), low, high, default[2]),
            ];
        }
    }
    [0.5, 0.5, 0.5]
        .iter()
        .enumerate()
        .map(|(i, _)| clamp_float(None, low, high, default[i]))
        .collect::<Vec<_>>()
        .try_into()
        .unwrap_or(default)
}

fn clean_enum(v: Option<&Value>, allowed: &[&str], default: &str) -> String {
    if let Some(s) = v.and_then(Value::as_str) {
        let lowered = s.trim().to_lowercase();
        if allowed.contains(&lowered.as_str()) {
            return lowered;
        }
    }
    if allowed.contains(&default) {
        default.to_string()
    } else {
        allowed[0].to_string()
    }
}

pub fn clamp_model_config(
    raw: Option<&Value>,
    base: Option<&ModelInferenceConfig>,
) -> ModelInferenceConfig {
    let b = base.cloned().unwrap_or_default();
    let get = |k: &str| raw.and_then(|r| r.get(k));
    ModelInferenceConfig {
        batch_size: clamp_int(get("batch_size"), 1, 64, b.batch_size),
        temperature: clamp_float(get("temperature"), 0.05, 5.0, b.temperature),
        input_size: clamp_int(get("input_size"), 64, 2048, b.input_size),
        input_layout: clean_enum(get("input_layout"), VALID_INPUT_LAYOUTS, &b.input_layout),
        color_space: clean_enum(get("color_space"), VALID_COLOR_SPACES, &b.color_space),
        resize_mode: clean_enum(get("resize_mode"), VALID_RESIZE_MODES, &b.resize_mode),
        interpolation: clean_enum(get("interpolation"), VALID_INTERPOLATIONS, &b.interpolation),
        normalization: clean_enum(get("normalization"), VALID_NORMALIZATIONS, &b.normalization),
        norm_mean: clamp_vec3(get("norm_mean"), -10.0, 10.0, b.norm_mean),
        norm_std: clamp_vec3(get("norm_std"), 0.001, 10.0, b.norm_std),
        output_activation: clean_enum(
            get("output_activation"),
            VALID_OUTPUT_ACTIVATIONS,
            &b.output_activation,
        ),
        output_index: clamp_int(get("output_index"), 0, 15, b.output_index),
    }
}

pub fn clamp_threshold(v: Option<&Value>, default: f64) -> f64 {
    clamp_float(v, 0.0, 1.0, default)
}

pub fn builtin_default_config(model: &str) -> Option<ModelInferenceConfig> {
    if model == "pixai-tagger-v1.0" {
        return Some(ModelInferenceConfig {
            batch_size: optimal_batch_size(model),
            input_size: 1008,
            input_layout: "nchw".into(),
            color_space: "rgb".into(),
            resize_mode: "pad_black".into(),
            interpolation: "bilinear".into(),
            normalization: "minus_one_to_one".into(),
            // Mexes FP16 bakes sigmoid in; legacy FP32 emits logits. "auto"
            // resolves per output range for whichever repo is active.
            output_activation: "auto".into(),
            ..ModelInferenceConfig::default()
        });
    }
    if builtin_repo(model).is_some() {
        return Some(ModelInferenceConfig {
            batch_size: optimal_batch_size(model),
            ..ModelInferenceConfig::default()
        });
    }
    None
}

// ---------------------------------------------------------------------------
// Labels (upstream parse_label_data)
// ---------------------------------------------------------------------------

#[derive(Debug, Clone)]
pub struct TagData {
    pub names: Vec<String>,
    pub categories: Vec<String>,
    pub is_pixai: bool,
    pub label_format: String,
}

impl TagData {
    pub fn num_labels(&self) -> usize {
        self.names.len()
    }
    pub fn indices_for(&self, category: &str) -> Vec<usize> {
        self.categories
            .iter()
            .enumerate()
            .filter(|(_, c)| c.as_str() == category)
            .map(|(i, _)| i)
            .collect()
    }
}

pub fn normalize_category_name(raw: Option<&Value>) -> String {
    match raw {
        None | Some(Value::Null) => "general".into(),
        Some(Value::Bool(_)) => "general".into(),
        Some(Value::Number(n)) => match n.as_i64() {
            Some(0) => "general",
            Some(1) => "artist",
            Some(3) => "copyright",
            Some(4) => "character",
            Some(5) => "meta",
            Some(9) => "rating",
            _ => "general",
        }
        .into(),
        Some(Value::String(s)) => {
            let t = s.trim().to_lowercase();
            if !t.is_empty() && t.chars().all(|c| c.is_ascii_digit()) {
                if let Ok(n) = t.parse::<i64>() {
                    return normalize_category_name(Some(&json!(n)));
                }
            }
            match t.as_str() {
                "general" | "gen" => "general",
                "character" | "char" | "characters" => "character",
                "copyright" | "series" | "ip" | "copyrights" => "copyright",
                "artist" | "style" | "creator" | "artists" => "artist",
                "meta" | "metadata" | "year" => "meta",
                "rating" | "ratings" => "rating",
                _ => "general",
            }
            .into()
        }
        _ => "general".into(),
    }
}

fn finalize_labels(
    names: Vec<String>,
    cats: Vec<String>,
    format: &str,
    is_pixai: bool,
) -> Result<TagData, String> {
    if names.is_empty() || !names.iter().any(|n| !n.trim().is_empty()) {
        return Err("Label file contains no valid tags".into());
    }
    Ok(TagData {
        names,
        categories: cats,
        is_pixai,
        label_format: format.into(),
    })
}

fn parse_csv_rows(text: &str) -> Vec<Vec<String>> {
    let mut rows: Vec<Vec<String>> = Vec::new();
    let mut row: Vec<String> = Vec::new();
    let mut field = String::new();
    let mut in_quotes = false;
    let mut chars = text.chars().peekable();
    while let Some(c) = chars.next() {
        if in_quotes {
            if c == '"' {
                if chars.peek() == Some(&'"') {
                    chars.next();
                    field.push('"');
                } else {
                    in_quotes = false;
                }
            } else {
                field.push(c);
            }
        } else if c == '"' {
            in_quotes = true;
        } else if c == ',' {
            row.push(std::mem::take(&mut field));
        } else if c == '\n' || c == '\r' {
            if c == '\r' && chars.peek() == Some(&'\n') {
                chars.next();
            }
            row.push(std::mem::take(&mut field));
            rows.push(std::mem::take(&mut row));
        } else {
            field.push(c);
        }
    }
    if !field.is_empty() || !row.is_empty() {
        row.push(field);
        rows.push(row);
    }
    rows.into_iter()
        .filter(|r| !(r.len() == 1 && r[0].trim().is_empty()))
        .collect()
}

pub fn parse_label_data(label_path: &Path) -> Result<TagData, String> {
    let lower = label_path
        .extension()
        .map(|e| e.to_string_lossy().to_lowercase())
        .unwrap_or_default();
    let text = std::fs::read_to_string(label_path)
        .map_err(|e| format!("Failed to read label file '{}': {e}", label_path.display()))?;

    if lower == "json" {
        let data: Value =
            serde_json::from_str(&text).map_err(|e| format!("Invalid label JSON: {e}"))?;
        return parse_label_json(&data);
    }
    if lower == "txt" {
        let lines: Vec<String> = text
            .lines()
            .map(|l| l.trim().to_string())
            .filter(|l| !l.is_empty())
            .collect();
        let n = lines.len();
        return finalize_labels(lines, vec!["general".into(); n], "txt", false);
    }
    // CSV
    let rows = parse_csv_rows(&text);
    if rows.is_empty() {
        return Err("CSV label file is empty".into());
    }
    let header = &rows[0];
    let col = |names: &[&str]| -> Option<usize> {
        header
            .iter()
            .position(|h| names.contains(&h.trim().to_lowercase().as_str()))
    };
    let name_col =
        col(&["name", "tag", "tag_name"]).or(if header.len() == 1 { Some(0) } else { None });
    let Some(name_col) = name_col else {
        return Err("CSV label file must contain a 'name' or 'tag' column".into());
    };
    let cat_col = col(&["category"]);
    let mut names = Vec::new();
    let mut cats = Vec::new();
    for r in &rows[1..] {
        names.push(
            r.get(name_col)
                .map(|s| s.trim().to_string())
                .unwrap_or_default(),
        );
        cats.push(match cat_col.and_then(|c| r.get(c)) {
            Some(v) => normalize_category_name(Some(&Value::String(v.clone()))),
            None => "general".into(),
        });
    }
    finalize_labels(names, cats, "csv", false)
}

fn parse_label_json(data: &Value) -> Result<TagData, String> {
    if let Some(obj) = data.as_object() {
        // PixAI v1.0
        if let Some(cats) = obj.get("categories").and_then(Value::as_array) {
            let mut max_end: i64 = 0;
            for c in cats {
                if let (Some(off), Some(tags)) = (
                    c.get("offset").and_then(Value::as_i64),
                    c.get("tags").and_then(Value::as_array),
                ) {
                    max_end = max_end.max(off + tags.len() as i64);
                }
            }
            let num_classes = obj
                .get("num_classes")
                .and_then(Value::as_i64)
                .unwrap_or(0)
                .max(max_end);
            if num_classes <= 0 {
                return Err("PixAI label JSON contains no tag classes".into());
            }
            let n = num_classes as usize;
            let mut names = vec![String::new(); n];
            let mut all_cats = vec!["general".to_string(); n];
            for c in cats {
                let cname = normalize_category_name(c.get("name"));
                let offset = c.get("offset").and_then(Value::as_i64).unwrap_or(0) as usize;
                if let Some(tags) = c.get("tags").and_then(Value::as_array) {
                    for (i, tag) in tags.iter().enumerate() {
                        if offset + i < n {
                            names[offset + i] = tag.as_str().unwrap_or_default().to_string();
                            all_cats[offset + i] = cname.clone();
                        }
                    }
                }
            }
            return finalize_labels(names, all_cats, "pixai_json", true);
        }
        // PixAI v0.9
        if let (Some(tag_map), Some(tag_split)) = (
            obj.get("tag_map").and_then(Value::as_object),
            obj.get("tag_split").and_then(Value::as_object),
        ) {
            if tag_map.is_empty() {
                return Err("tag_map in label JSON is empty".into());
            }
            let max_idx = tag_map
                .values()
                .filter_map(Value::as_i64)
                .max()
                .unwrap_or(0);
            let n = (max_idx + 1) as usize;
            let mut names = vec![String::new(); n];
            let mut all_cats = vec!["general".to_string(); n];
            let gen = tag_split
                .get("gen_tag_count")
                .and_then(Value::as_i64)
                .unwrap_or(0);
            let char_count = tag_split
                .get("character_tag_count")
                .and_then(Value::as_i64)
                .unwrap_or(0);
            for (tag, idx_val) in tag_map {
                if let Some(idx) = idx_val.as_i64() {
                    if idx >= 0 && (idx as usize) < n {
                        names[idx as usize] = tag.clone();
                        if idx >= gen && idx < gen + char_count {
                            all_cats[idx as usize] = "character".into();
                        }
                    }
                }
            }
            return finalize_labels(names, all_cats, "pixai_v09_json", true);
        }
        // Camie
        let tag_mapping = obj
            .get("dataset_info")
            .and_then(|d| d.get("tag_mapping"))
            .or_else(|| obj.get("tag_mapping"))
            .or_else(|| {
                if obj.contains_key("idx_to_tag") {
                    Some(data)
                } else {
                    None
                }
            });
        if let Some(tm) = tag_mapping
            .and_then(Value::as_object)
            .and_then(|m| m.get("idx_to_tag"))
            .and_then(Value::as_object)
        {
            if tm.is_empty() {
                return Err("idx_to_tag in label JSON is empty".into());
            }
            let tag_to_cat: HashMap<String, Value> = tag_mapping
                .and_then(|m| m.get("tag_to_category"))
                .and_then(Value::as_object)
                .map(|o| o.iter().map(|(k, v)| (k.clone(), v.clone())).collect())
                .unwrap_or_default();
            let max_idx = tm
                .keys()
                .filter_map(|k| k.parse::<i64>().ok())
                .max()
                .unwrap_or(0);
            let n = (max_idx + 1) as usize;
            let mut names = vec![String::new(); n];
            let mut all_cats = vec!["general".to_string(); n];
            for (k2, tag) in tm {
                if let Ok(idx) = k2.parse::<usize>() {
                    if idx < n {
                        let ts = tag.as_str().unwrap_or_default().to_string();
                        all_cats[idx] = normalize_category_name(tag_to_cat.get(&ts));
                        names[idx] = ts;
                    }
                }
            }
            return finalize_labels(names, all_cats, "camie_json", false);
        }
        if !obj.is_empty() {
            // {"tag": idx}
            if obj.values().all(|v| v.is_i64() && !v.is_boolean()) {
                let max_idx = obj.values().filter_map(Value::as_i64).min();
                let _ = max_idx;
                let hi = obj.values().filter_map(Value::as_i64).max().unwrap_or(0);
                if hi < 0 {
                    return Err("Tag index in JSON cannot be negative".into());
                }
                let n = (hi + 1) as usize;
                let mut names = vec![String::new(); n];
                for (tag, idx_val) in obj {
                    if let Some(idx) = idx_val.as_i64() {
                        if idx >= 0 && (idx as usize) < n {
                            names[idx as usize] = tag.clone();
                        }
                    }
                }
                return finalize_labels(names, vec!["general".into(); n], "dict_json", false);
            }
            // {"0": "tag"} / {"0": {"name":..,"category":..}}
            if obj
                .keys()
                .all(|k| !k.is_empty() && k.chars().all(|c| c.is_ascii_digit()))
            {
                let hi = obj
                    .keys()
                    .filter_map(|k| k.parse::<usize>().ok())
                    .max()
                    .unwrap_or(0);
                let n = hi + 1;
                let mut names = vec![String::new(); n];
                let mut all_cats = vec!["general".to_string(); n];
                for (k2, v) in obj {
                    if let Ok(idx) = k2.parse::<usize>() {
                        if idx < n {
                            if let Some(d) = v.as_object() {
                                names[idx] = d
                                    .get("name")
                                    .or_else(|| d.get("tag"))
                                    .and_then(Value::as_str)
                                    .unwrap_or_default()
                                    .to_string();
                                all_cats[idx] = normalize_category_name(d.get("category"));
                            } else {
                                names[idx] = v.as_str().unwrap_or_default().to_string();
                            }
                        }
                    }
                }
                return finalize_labels(names, all_cats, "dict_json", false);
            }
        }
        return Err("Unsupported JSON label file structure".into());
    }
    if let Some(arr) = data.as_array() {
        if arr.is_empty() {
            return Err("Unsupported JSON label file structure".into());
        }
        let mut names = Vec::new();
        let mut cats = Vec::new();
        for item in arr {
            if let Some(d) = item.as_object() {
                names.push(
                    d.get("name")
                        .or_else(|| d.get("tag"))
                        .and_then(Value::as_str)
                        .unwrap_or_default()
                        .to_string(),
                );
                cats.push(normalize_category_name(d.get("category")));
            } else {
                names.push(item.as_str().unwrap_or_default().to_string());
                cats.push("general".into());
            }
        }
        return finalize_labels(names, cats, "list_json", false);
    }
    Err("Unsupported JSON label file structure".into())
}

// ---------------------------------------------------------------------------
// Custom models (data/custom_models.json + data/custom_models/<slug>/)
// ---------------------------------------------------------------------------

pub fn load_custom_models_map(ctx: &TaggerCtx) -> Map<String, Value> {
    match std::fs::read_to_string(ctx.custom_models_json()) {
        Ok(text) => serde_json::from_str::<Value>(&text)
            .ok()
            .and_then(|v| v.as_object().cloned())
            .unwrap_or_default(),
        Err(_) => Map::new(),
    }
}

fn save_custom_models_map(ctx: &TaggerCtx, map: &Map<String, Value>) -> Result<(), String> {
    let path = ctx.custom_models_json();
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent).map_err(|e| e.to_string())?;
    }
    let tmp = path.with_extension(format!("tmp.{}", random_hex(8)));
    std::fs::write(
        &tmp,
        serde_json::to_string_pretty(&Value::Object(map.clone())).unwrap(),
    )
    .map_err(|e| e.to_string())?;
    std::fs::rename(&tmp, &path).map_err(|e| {
        let _ = std::fs::remove_file(&tmp);
        e.to_string()
    })
}

pub fn custom_model_entry(ctx: &TaggerCtx, model_id: &str) -> Option<Value> {
    load_custom_models_map(ctx).get(model_id).cloned()
}

pub fn custom_model_ids(ctx: &TaggerCtx) -> Vec<String> {
    load_custom_models_map(ctx).keys().cloned().collect()
}

fn safe_model_dir(ctx: &TaggerCtx, slug: &str) -> Result<PathBuf, String> {
    if slug.is_empty()
        || slug.contains('/')
        || slug.contains('\\')
        || slug.contains("..")
        || slug.starts_with('.')
    {
        return Err("Invalid custom model slug".into());
    }
    let root = ctx.custom_models_dir.clone();
    let candidate = root.join(slug);
    let root_c = root.canonicalize().unwrap_or(root.clone());
    match candidate.canonicalize() {
        Ok(c) => {
            if !c.starts_with(&root_c) || c == root_c {
                return Err("Custom model path escapes storage root".into());
            }
            Ok(c)
        }
        Err(_) => Ok(candidate),
    }
}

pub fn custom_model_paths(ctx: &TaggerCtx, model_id: &str) -> Result<(PathBuf, PathBuf), String> {
    let entry = custom_model_entry(ctx, model_id)
        .ok_or_else(|| format!("Custom model '{model_id}' not found"))?;
    let slug = entry
        .get("slug")
        .and_then(Value::as_str)
        .unwrap_or_default()
        .to_string();
    let dir = safe_model_dir(ctx, &slug)?;
    let mf = entry
        .get("model_file")
        .and_then(Value::as_str)
        .unwrap_or_default();
    let lf = entry
        .get("label_file")
        .and_then(Value::as_str)
        .unwrap_or_default();
    let mf_name = Path::new(mf)
        .file_name()
        .map(|s| s.to_string_lossy().into_owned())
        .unwrap_or_default();
    let lf_name = Path::new(lf)
        .file_name()
        .map(|s| s.to_string_lossy().into_owned())
        .unwrap_or_default();
    Ok((dir.join(mf_name), dir.join(lf_name)))
}

pub fn custom_files_present(ctx: &TaggerCtx, model_id: &str) -> bool {
    match custom_model_paths(ctx, model_id) {
        Ok((m, l)) => m.is_file() && l.is_file(),
        Err(_) => false,
    }
}

pub fn custom_default_config(ctx: &TaggerCtx, model_id: &str) -> Option<ModelInferenceConfig> {
    let entry = custom_model_entry(ctx, model_id)?;
    Some(clamp_model_config(entry.get("default_config"), None))
}

pub fn custom_effective_config(ctx: &TaggerCtx, model_id: &str) -> Option<ModelInferenceConfig> {
    let entry = custom_model_entry(ctx, model_id)?;
    let default = clamp_model_config(entry.get("default_config"), None);
    Some(clamp_model_config(entry.get("config"), Some(&default)))
}

pub fn custom_update_config(
    ctx: &TaggerCtx,
    model_id: &str,
    raw: &Value,
) -> Result<ModelInferenceConfig, String> {
    let mut map = load_custom_models_map(ctx);
    let entry = map
        .get_mut(model_id)
        .ok_or_else(|| format!("Custom model '{model_id}' not found"))?;
    let default_cfg = clamp_model_config(entry.get("default_config"), None);
    let current = clamp_model_config(entry.get("config"), Some(&default_cfg));
    let mut merged = serde_json::to_value(&current).unwrap_or_else(|_| json!({}));
    if let (Some(mo), Some(ro)) = (merged.as_object_mut(), raw.as_object()) {
        for (k, v) in ro {
            mo.insert(k.clone(), v.clone());
        }
    }
    let clamped = clamp_model_config(Some(&merged), Some(&default_cfg));
    if let Some(obj) = entry.as_object_mut() {
        obj.insert("config".into(), clamped.to_value());
        obj.insert("updated_at".into(), json!(utc_now_iso()));
    }
    save_custom_models_map(ctx, &map)?;
    Ok(clamped)
}

pub fn custom_delete_model(ctx: &TaggerCtx, model_id: &str) -> Result<Value, String> {
    let mut map = load_custom_models_map(ctx);
    let entry = map
        .remove(model_id)
        .ok_or_else(|| format!("Custom model '{model_id}' not found"))?;
    if let Some(slug) = entry.get("slug").and_then(Value::as_str) {
        if let Ok(dir) = safe_model_dir(ctx, slug) {
            let _ = std::fs::remove_dir_all(dir);
        }
    }
    save_custom_models_map(ctx, &map)?;
    Ok(entry)
}

pub fn custom_size_bytes(ctx: &TaggerCtx, model_id: &str) -> u64 {
    let Some(entry) = custom_model_entry(ctx, model_id) else {
        return 0;
    };
    if let Some(slug) = entry.get("slug").and_then(Value::as_str) {
        if let Ok(dir) = safe_model_dir(ctx, slug) {
            let mut total = 0u64;
            if let Ok(rd) = std::fs::read_dir(&dir) {
                for e in rd.flatten() {
                    if e.path().is_file() {
                        total += e.metadata().map(|m| m.len()).unwrap_or(0);
                    }
                }
            }
            return total;
        }
    }
    entry.get("size_bytes").and_then(Value::as_u64).unwrap_or(0)
}

fn slugify(name: &str) -> String {
    let mut out = String::new();
    let mut last_dash = false;
    for c in name.chars() {
        let mapped = if c.is_ascii_alphanumeric() || c == '.' || c == '_' || c == '-' {
            c.to_ascii_lowercase()
        } else if c.is_whitespace() {
            '-'
        } else {
            continue;
        };
        if mapped == '-' || mapped == '_' {
            if last_dash || out.is_empty() {
                continue;
            }
            last_dash = true;
            out.push('-');
        } else {
            last_dash = false;
            out.push(mapped);
        }
    }
    let trimmed = out.trim_matches(['-', '.', '_']).to_string();
    let cut: String = trimmed.chars().take(64).collect();
    let cut = cut.trim_end_matches(['-', '.', '_']).to_string();
    if cut.is_empty() {
        "model".into()
    } else {
        cut
    }
}

pub fn random_hex(bytes: usize) -> String {
    let mut buf = vec![0u8; bytes];
    getrandom::getrandom(&mut buf).unwrap_or_else(|_| {
        // Fallback: time-based (only used for temp file names).
        let t = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_nanos() as u64)
            .unwrap_or(0);
        for (i, b) in buf.iter_mut().enumerate() {
            *b = ((t >> ((i % 8) * 8)) & 0xff) as u8 ^ (i as u8).wrapping_mul(31);
        }
    });
    hex::encode(buf)
}

pub fn utc_now_iso() -> String {
    chrono::Utc::now().to_rfc3339_opts(chrono::SecondsFormat::Micros, true)
}

pub fn sanitize_uploaded_filename(raw: &str) -> Result<String, String> {
    if raw.is_empty() || raw.contains('\0') {
        return Err("Uploaded file is missing a filename".into());
    }
    let cleaned = raw.trim().replace('\\', "/");
    let base = Path::new(&cleaned)
        .file_name()
        .map(|s| s.to_string_lossy().into_owned())
        .unwrap_or_default();
    if base.is_empty() || base == "." || base == ".." || base.starts_with('.') {
        return Err(format!("Invalid filename: '{raw}'"));
    }
    if base.len() > 200 {
        let prefix: String = base.chars().take(40).collect();
        return Err(format!("Filename is too long: '{prefix}...'"));
    }
    if base
        .chars()
        .any(|c| (c as u32) < 0x20 || (c as u32) == 0x7f)
    {
        return Err("Filename contains invalid control characters".into());
    }
    Ok(base)
}

/// Returns (safe_name, role) where role is model|label|config|extra.
pub fn classify_uploaded_filename(filename: &str) -> Result<(String, String), String> {
    let safe = sanitize_uploaded_filename(filename)?;
    let lower = safe.to_lowercase();
    if [
        "config.json",
        "preprocessor_config.json",
        "model_config.json",
    ]
    .contains(&lower.as_str())
    {
        return Ok((safe, "config".into()));
    }
    let ext = Path::new(&lower)
        .extension()
        .map(|e| format!(".{}", e.to_string_lossy()))
        .unwrap_or_default();
    let role = match ext.as_str() {
        ".onnx" => "model",
        ".csv" | ".json" | ".txt" => "label",
        ".data" | ".onnx_data" | ".pb" | ".bin" | ".weights" => "extra",
        _ => {
            return Err(format!(
                "Unsupported file type '{safe}'. Allowed extensions: .onnx (model), .csv/.json/.txt (labels or config.json), .data/.onnx_data/.pb/.bin/.weights (external weights)."
            ))
        }
    };
    Ok((safe, role.into()))
}

fn is_model_config_json(path: &Path) -> bool {
    if path.extension().map(|e| e.to_string_lossy().to_lowercase()) != Some("json".into()) {
        return false;
    }
    let Ok(data) = std::fs::read_to_string(path).and_then(|t| {
        serde_json::from_str::<Value>(&t)
            .map_err(|e| std::io::Error::new(std::io::ErrorKind::InvalidData, e))
    }) else {
        return false;
    };
    let Some(obj) = data.as_object() else {
        return false;
    };
    if ["categories", "tag_map", "idx_to_tag", "tag_mapping"]
        .iter()
        .any(|k| obj.contains_key(*k))
    {
        return false;
    }
    if obj
        .get("dataset_info")
        .and_then(|d| d.get("tag_mapping"))
        .is_some()
    {
        return false;
    }
    [
        "input_size",
        "test_input_size",
        "pretrained_cfg",
        "mean",
        "std",
        "image_mean",
        "image_std",
        "interpolation",
        "crop_mode",
        "architecture",
        "hf_hub_id",
    ]
    .iter()
    .any(|k| obj.contains_key(*k))
}

const IMAGENET_MEAN: [f64; 3] = [0.485, 0.456, 0.406];
const IMAGENET_STD: [f64; 3] = [0.229, 0.224, 0.225];

type ParsedModelConfig = (
    Map<String, Value>,
    Option<String>,
    Option<i64>,
    Option<String>,
    Option<String>,
);

fn parse_model_config_json(path: &Path) -> Result<ParsedModelConfig, String> {
    let text = std::fs::read_to_string(path)
        .map_err(|e| format!("Failed to parse config file '{}': {e}", path.display()))?;
    let raw: Value = serde_json::from_str(&text)
        .map_err(|e| format!("Failed to parse config file '{}': {e}", path.display()))?;
    let Some(raw_obj) = raw.as_object() else {
        return Err(format!(
            "Config file '{}' must be a JSON object.",
            path.display()
        ));
    };
    let mut merged: Map<String, Value> = Map::new();
    if let Some(pc) = raw_obj.get("pretrained_cfg").and_then(Value::as_object) {
        for (k, v) in pc {
            merged.insert(k.clone(), v.clone());
        }
    }
    for (k, v) in raw_obj {
        merged.insert(k.clone(), v.clone());
    }
    let get = |k: &str| merged.get(k);
    let mut overrides: Map<String, Value> = Map::new();

    let size_spec = get("test_input_size")
        .or_else(|| get("input_size"))
        .cloned();
    match &size_spec {
        Some(Value::Array(a)) if (a.len() == 3 || a.len() == 4) => {
            let dims: Vec<i64> = a.iter().filter_map(Value::as_i64).collect();
            if dims.len() == a.len() && dims.iter().all(|d| *d > 0) {
                let dims3: &[i64] = if dims.len() == 4 { &dims[1..] } else { &dims };
                if dims3[0] == 3 {
                    overrides.insert("input_layout".into(), json!("nchw"));
                    overrides.insert("input_size".into(), json!(dims3[1]));
                } else if dims3[2] == 3 {
                    overrides.insert("input_layout".into(), json!("nhwc"));
                    overrides.insert("input_size".into(), json!(dims3[0]));
                }
            }
        }
        Some(Value::Number(n)) => {
            if let Some(i) = n.as_i64() {
                if i > 0 {
                    overrides.insert("input_size".into(), json!(i));
                }
            }
        }
        _ => {
            if let Some(size) = get("size").and_then(Value::as_object) {
                let dim = size
                    .get("height")
                    .or_else(|| size.get("width"))
                    .or_else(|| size.get("shortest_edge"))
                    .and_then(Value::as_i64);
                if let Some(d) = dim {
                    if d > 0 {
                        overrides.insert("input_size".into(), json!(d));
                    }
                }
            }
        }
    }

    match get("interpolation").and_then(Value::as_str) {
        Some(interp) => {
            let mapped = match interp.trim().to_lowercase().as_str() {
                "bicubic" | "cubic" => Some("bicubic"),
                "bilinear" | "linear" => Some("bilinear"),
                "lanczos" => Some("lanczos"),
                _ => None,
            };
            if let Some(m) = mapped {
                overrides.insert("interpolation".into(), json!(m));
            }
        }
        None => {
            if let Some(r) = get("resample").and_then(Value::as_i64) {
                let m = match r {
                    1 => Some("lanczos"),
                    2 => Some("bilinear"),
                    3 => Some("bicubic"),
                    _ => None,
                };
                if let Some(m) = m {
                    overrides.insert("interpolation".into(), json!(m));
                }
            }
        }
    }

    if let Some(cm) = get("crop_mode").and_then(Value::as_str) {
        match cm.trim().to_lowercase().as_str() {
            "squash" => {
                overrides.insert("resize_mode".into(), json!("stretch"));
            }
            "border" | "pad" | "letterbox" => {
                let fill = get("fill_color");
                let black = matches!(fill, Some(Value::Number(n)) if n.as_i64() == Some(0))
                    || matches!(fill, Some(Value::Array(a)) if a.len() == 3 && a.iter().all(|v| v.as_i64() == Some(0)));
                overrides.insert(
                    "resize_mode".into(),
                    json!(if black { "pad_black" } else { "pad_white" }),
                );
            }
            _ => {}
        }
    }

    let raw_mean = get("mean").or_else(|| get("image_mean")).cloned();
    let raw_std = get("std").or_else(|| get("image_std")).cloned();
    let vec3 = |v: &Option<Value>| -> Option<[f64; 3]> {
        let arr = v.as_ref()?.as_array()?;
        if arr.len() != 3 {
            return None;
        }
        Some([arr[0].as_f64()?, arr[1].as_f64()?, arr[2].as_f64()?])
    };
    if let (Some(m), Some(s)) = (vec3(&raw_mean), vec3(&raw_std)) {
        overrides.insert("color_space".into(), json!("rgb"));
        overrides.insert("norm_mean".into(), json!(m));
        overrides.insert("norm_std".into(), json!(s));
        let close =
            |a: [f64; 3], b: [f64; 3]| a.iter().zip(b.iter()).all(|(x, y)| (x - y).abs() <= 1e-3);
        let norm = if close(m, IMAGENET_MEAN) && close(s, IMAGENET_STD) {
            "imagenet"
        } else if close(m, [0.5, 0.5, 0.5]) && close(s, [0.5, 0.5, 0.5]) {
            "minus_one_to_one"
        } else if close(m, [0.0, 0.0, 0.0]) && close(s, [1.0, 1.0, 1.0]) {
            "zero_to_one"
        } else {
            "custom"
        };
        overrides.insert("normalization".into(), json!(norm));
    } else if get("do_rescale") == Some(&Value::Bool(false)) {
        overrides.insert("normalization".into(), json!("none_255"));
    }

    let suggested = get("hf_hub_id")
        .and_then(Value::as_str)
        .filter(|s| !s.trim().is_empty())
        .map(|s| s.trim().rsplit('/').next().unwrap_or(s).to_string())
        .or_else(|| {
            get("architecture")
                .and_then(Value::as_str)
                .filter(|s| !s.trim().is_empty())
                .map(|s| s.trim().to_string())
        });
    let num_classes = get("num_classes")
        .and_then(Value::as_i64)
        .filter(|n| *n > 0);
    let hf = get("hf_hub_id")
        .and_then(Value::as_str)
        .filter(|s| !s.trim().is_empty())
        .map(|s| s.trim().to_string());
    let arch = get("architecture")
        .and_then(Value::as_str)
        .map(|s| s.to_string());
    Ok((overrides, suggested, num_classes, hf, arch))
}

// ---------------------------------------------------------------------------
// ONNX Runtime plumbing (load-dynamic, explicit providers)
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DevicePref {
    Auto,
    Cuda,
    Cpu,
}

pub fn device_pref() -> DevicePref {
    match std::env::var("BLOMBOORU_WD_TAGGER_DEVICE")
        .unwrap_or_default()
        .trim()
        .to_lowercase()
        .as_str()
    {
        "cuda" => DevicePref::Cuda,
        "cpu" => DevicePref::Cpu,
        _ => DevicePref::Auto,
    }
}

fn ort_lib_candidates() -> Vec<PathBuf> {
    let mut out = Vec::new();
    if let Ok(p) = std::env::var("ORT_DYLIB_PATH") {
        if !p.trim().is_empty() {
            out.push(PathBuf::from(p.trim()));
            return out;
        }
    }
    let names: &[&str] = if cfg!(windows) {
        &["onnxruntime.dll"]
    } else if cfg!(target_os = "macos") {
        &["libonnxruntime.dylib"]
    } else {
        &["libonnxruntime.so"]
    };
    if let Ok(ld) = std::env::var("LD_LIBRARY_PATH") {
        for dir in ld.split(':') {
            if dir.is_empty() {
                continue;
            }
            for n in names {
                out.push(Path::new(dir).join(n));
            }
            // versioned sonames (libonnxruntime.so.1.x)
            if let Ok(rd) = std::fs::read_dir(dir) {
                for e in rd.flatten() {
                    let name = e.file_name().to_string_lossy().into_owned();
                    if names.iter().any(|n| name.starts_with(n)) {
                        out.push(e.path());
                    }
                }
            }
        }
    }
    for dir in [
        "/usr/local/lib",
        "/usr/lib",
        "/usr/lib64",
        "/opt/cuda-libs/onnxruntime/capi",
    ] {
        for n in names {
            out.push(Path::new(dir).join(n));
        }
    }
    out.push(PathBuf::from(names[0]));
    out
}

fn ort_env() -> Result<&'static ort::environment::Environment, String> {
    static ENV: OnceLock<ort::environment::Environment> = OnceLock::new();
    if let Some(env) = ENV.get() {
        return Ok(env);
    }
    // Cache successes only: a failure (e.g. the runtime not downloaded yet)
    // must not poison later calls once the library becomes available.
    let mut last_err: Option<String> = None;
    for cand in ort_lib_candidates() {
        match ort::init_from(&cand) {
            Ok(builder) => match builder.build() {
                Ok(env) => {
                    let _ = ENV.set(env);
                    return Ok(ENV
                        .get()
                        .expect("environment set above or by a racing thread"));
                }
                Err(e) => {
                    last_err = Some(format!(
                        "ONNX Runtime init failed ({}): {e}",
                        cand.display()
                    ));
                }
            },
            Err(e) => {
                last_err = Some(format!(
                    "failed to load ONNX Runtime from {}: {e}",
                    cand.display()
                ));
            }
        }
        // init_from loads the dylib globally on first success; a failed
        // build() is terminal, a failed load lets us try the next path.
        if last_err
            .as_deref()
            .map(|m| m.contains("init failed"))
            .unwrap_or(false)
        {
            break;
        }
    }
    Err(format!(
        "ONNX Runtime library is not available (download the CPU or CUDA runtime in Admin -> AI Tagger, or set ORT_DYLIB_PATH): {}",
        last_err.unwrap_or_default()
    ))
}

pub fn ort_available() -> bool {
    ort_env().is_ok()
}

// ---------------------------------------------------------------------------
// CUDA runtime libraries: on-demand download from Admin -> AI Tagger
//
// The single `:latest` image ships without ONNX Runtime. The admin panel
// offers three pinned runtime packs: "cpu" (onnxruntime CPU 1.23.2, ~17 MB,
// sufficient for CPU inference and the default for non-GPU hosts), "latest"
// (onnxruntime-gpu 1.23.2 + cuDNN 9.24), and "legacy" (onnxruntime-gpu
// 1.22.0 + cuDNN 9.10 for older drivers). Each pack is fetched as pinned
// PyPI wheels (SHA-256 verified),
// only their shared-library trees are extracted into data/cuda-libs/, and
// the process re-execs itself so the loader starts with those directories
// present in LD_LIBRARY_PATH (glibc prunes nonexistent search dirs at
// startup, before app code runs).
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CudaRuntimePin {
    Cpu,
    Latest,
    Legacy,
}

impl CudaRuntimePin {
    pub fn parse(raw: &str) -> Option<Self> {
        match raw.trim().to_ascii_lowercase().as_str() {
            "cpu" => Some(Self::Cpu),
            "latest" => Some(Self::Latest),
            "legacy" => Some(Self::Legacy),
            _ => None,
        }
    }
    pub fn id(self) -> &'static str {
        match self {
            Self::Cpu => "cpu",
            Self::Latest => "latest",
            Self::Legacy => "legacy",
        }
    }
    fn marker(self) -> &'static str {
        match self {
            Self::Cpu => "cpu-1.23.2",
            Self::Latest => "latest-1.23.2",
            Self::Legacy => "legacy-1.22.0",
        }
    }
    fn wheels(self) -> Vec<&'static WheelSpec> {
        match self {
            Self::Cpu => vec![&WHEEL_ORT_CPU],
            Self::Latest => std::iter::once(&WHEEL_ORT_LATEST)
                .chain(std::iter::once(&WHEEL_CUDNN_LATEST))
                .chain(DEP_WHEELS.iter())
                .collect(),
            Self::Legacy => std::iter::once(&WHEEL_ORT_LEGACY)
                .chain(std::iter::once(&WHEEL_CUDNN_LEGACY))
                .chain(DEP_WHEELS.iter())
                .collect(),
        }
    }
    pub fn total_bytes(self) -> u64 {
        self.wheels().iter().map(|w| w.size).sum()
    }
}

struct WheelSpec {
    file: &'static str,
    url: &'static str,
    sha256: &'static str,
    size: u64,
}

static WHEEL_ORT_LATEST: WheelSpec = WheelSpec {
    file: "onnxruntime_gpu-1.23.2-cp310-manylinux_2_27_x86_64.manylinux_2_28_x86_64.whl",
    url: "https://files.pythonhosted.org/packages/cb/ae/39283748c68a96be4f5f8a9561e0e3ca92af1eae6c2b1c07fb1da5f65cd1/onnxruntime_gpu-1.23.2-cp310-cp310-manylinux_2_27_x86_64.manylinux_2_28_x86_64.whl",
    sha256: "18de50c6c8eea50acc405ea13d299aec593e46478d7a22cd32cdbbdf7c42899d",
    size: 300_525_411,
};
static WHEEL_ORT_CPU: WheelSpec = WheelSpec {
    file: "onnxruntime-1.23.2-cp310-cp310-manylinux_2_27_x86_64.manylinux_2_28_x86_64.whl",
    url: "https://files.pythonhosted.org/packages/fb/56/179bf90679984c85b417664c26aae4f427cba7514bd2d65c43b181b7b08b/onnxruntime-1.23.2-cp310-cp310-manylinux_2_27_x86_64.manylinux_2_28_x86_64.whl",
    sha256: "4ca88747e708e5c67337b0f65eed4b7d0dd70d22ac332038c9fc4635760018f7",
    size: 17_370_357,
};
static WHEEL_ORT_LEGACY: WheelSpec = WheelSpec {
    file: "onnxruntime_gpu-1.22.0-cp310-manylinux_2_27_x86_64.manylinux_2_28_x86_64.whl",
    url: "https://files.pythonhosted.org/packages/27/76/81de592072d6a41553b1523e15447f0ef94392e8f4cb98fda42909f24f9b/onnxruntime_gpu-1.22.0-cp310-cp310-manylinux_2_27_x86_64.manylinux_2_28_x86_64.whl",
    sha256: "965da7d33a54917e8e5176f292cc22640819f328370f4fb86087908745b03708",
    size: 283_205_327,
};
static WHEEL_CUDNN_LATEST: WheelSpec = WheelSpec {
    file: "nvidia_cudnn_cu12-9.24.0.43-py3-none-manylinux_2_27_x86_64.whl",
    url: "https://files.pythonhosted.org/packages/10/13/b8887c869cf2471339a24b60d3c28e761facbb534935f572b61423371abb/nvidia_cudnn_cu12-9.24.0.43-py3-none-manylinux_2_27_x86_64.whl",
    sha256: "f424192dd85e7d29f44be18df2dae4c80d32c67a29c0d42f5c283c40cfdf871c",
    size: 799_083_985,
};
static WHEEL_CUDNN_LEGACY: WheelSpec = WheelSpec {
    file: "nvidia_cudnn_cu12-9.10.2.21-py3-none-manylinux_2_27_x86_64.whl",
    url: "https://files.pythonhosted.org/packages/ba/51/e123d997aa098c61d029f76663dedbfb9bc8dcf8c60cbd6adbe42f76d049/nvidia_cudnn_cu12-9.10.2.21-py3-none-manylinux_2_27_x86_64.whl",
    sha256: "949452be657fa16687d0930933f032835951ef0892b37d2d53824d1a84dc97a8",
    size: 706_758_467,
};
/// Shared `onnxruntime-gpu[cuda]` dependencies, identical for both pins
/// (resolved from the onnxruntime-gpu[cuda] dependency metadata).
static DEP_WHEELS: [WheelSpec; 6] = [
    WheelSpec {
        file: "nvidia_cublas_cu12-12.9.3.13-py3-none-manylinux_2_27_x86_64.whl",
        url: "https://files.pythonhosted.org/packages/7b/ea/9b6c36aef90766eebb4763aded157039e797ae9789c9c216e960d1d3cd47/nvidia_cublas_cu12-12.9.3.13-py3-none-manylinux_2_27_x86_64.whl",
        sha256: "d7d51055f161b317c7105ddaae90e71eda059026074ffef93cf7cde2886bfe72",
        size: 581_217_458,
    },
    WheelSpec {
        file: "nvidia_cuda_runtime_cu12-12.9.79-py3-none-manylinux2014_x86_64.manylinux_2_17_x86_64.whl",
        url: "https://files.pythonhosted.org/packages/bc/46/a92db19b8309581092a3add7e6fceb4c301a3fd233969856a8cbf042cd3c/nvidia_cuda_runtime_cu12-12.9.79-py3-none-manylinux2014_x86_64.manylinux_2_17_x86_64.whl",
        sha256: "25bba2dfb01d48a9b59ca474a1ac43c6ebf7011f1b0b8cc44f54eb6ac48a96c3",
        size: 3_493_179,
    },
    WheelSpec {
        file: "nvidia_cufft_cu12-11.4.1.4-py3-none-manylinux2014_x86_64.manylinux_2_17_x86_64.whl",
        url: "https://files.pythonhosted.org/packages/95/f4/61e6996dd20481ee834f57a8e9dca28b1869366a135e0d42e2aa8493bdd4/nvidia_cufft_cu12-11.4.1.4-py3-none-manylinux2014_x86_64.manylinux_2_17_x86_64.whl",
        sha256: "c67884f2a7d276b4b80eb56a79322a95df592ae5e765cf1243693365ccab4e28",
        size: 200_877_592,
    },
    WheelSpec {
        file: "nvidia_curand_cu12-10.3.10.19-py3-none-manylinux_2_27_x86_64.whl",
        url: "https://files.pythonhosted.org/packages/31/44/193a0e171750ca9f8320626e8a1f2381e4077a65e69e2fb9708bd479e34a/nvidia_curand_cu12-10.3.10.19-py3-none-manylinux_2_27_x86_64.whl",
        sha256: "49b274db4780d421bd2ccd362e1415c13887c53c214f0d4b761752b8f9f6aa1e",
        size: 68_295_626,
    },
    WheelSpec {
        file: "nvidia_cuda_nvrtc_cu12-12.9.86-py3-none-manylinux2010_x86_64.manylinux_2_12_x86_64.whl",
        url: "https://files.pythonhosted.org/packages/b8/85/e4af82cc9202023862090bfca4ea827d533329e925c758f0cde964cb54b7/nvidia_cuda_nvrtc_cu12-12.9.86-py3-none-manylinux2010_x86_64.manylinux_2_12_x86_64.whl",
        sha256: "210cf05005a447e29214e9ce50851e83fc5f4358df8b453155d5e1918094dcb4",
        size: 89_568_129,
    },
    WheelSpec {
        file: "nvidia_nvjitlink_cu12-12.9.86-py3-none-manylinux2010_x86_64.manylinux_2_12_x86_64.whl",
        url: "https://files.pythonhosted.org/packages/46/0c/c75bbfb967457a0b7670b8ad267bfc4fffdf341c074e0a80db06c24ccfd4/nvidia_nvjitlink_cu12-12.9.86-py3-none-manylinux2010_x86_64.manylinux_2_12_x86_64.whl",
        sha256: "e3f1171dbdc83c5932a45f0f4c99180a70de9bd2718c1ab77d14104f6d7147f9",
        size: 39_748_338,
    },
];

pub fn cuda_runtime_dir(ctx: &TaggerCtx) -> PathBuf {
    ctx.data_dir.join("cuda-libs")
}

pub fn cuda_gpu_visible() -> bool {
    cuda_device_visible()
}

/// Metadata for the two runtime packs, rendered (with translations) by the
/// admin UI's CUDA runtime menu.
pub fn cuda_flavors_info() -> Value {
    let mut out = Vec::new();
    for pin in [CudaRuntimePin::Cpu, CudaRuntimePin::Latest, CudaRuntimePin::Legacy] {
        out.push(json!({
            "id": pin.id(),
            "label_key": format!("admin.ai_tagger.cuda_runtime_{}", pin.id()),
            "hint_key": format!("admin.ai_tagger.cuda_runtime_{}_hint", pin.id()),
            "size_bytes": pin.total_bytes(),
        }));
    }
    json!(out)
}

/// Installed pack ("latest" / "legacy") when the marker and required
/// libraries are present, else None.
pub fn cuda_installed_flavor(libs_dir: &Path) -> Option<&'static str> {
    let raw = std::fs::read_to_string(libs_dir.join(".runtime-version")).ok()?;
    let marker = raw.trim();
    [CudaRuntimePin::Cpu, CudaRuntimePin::Latest, CudaRuntimePin::Legacy]
        .into_iter()
        .find(|p| p.marker() == marker && cuda_libs_tree_ready(libs_dir, *p))
        .map(|p| p.id())
}

fn dir_has_prefix(dir: &Path, prefix: &str) -> bool {
    std::fs::read_dir(dir)
        .map(|rd| {
            rd.flatten()
                .any(|e| e.file_name().to_string_lossy().starts_with(prefix))
        })
        .unwrap_or(false)
}

fn cuda_libs_tree_ready(libs_dir: &Path, pin: CudaRuntimePin) -> bool {
    let capi = libs_dir.join("onnxruntime/capi");
    if !dir_has_prefix(&capi, "libonnxruntime.so") {
        return false;
    }
    match pin {
        CudaRuntimePin::Cpu => true,
        CudaRuntimePin::Latest | CudaRuntimePin::Legacy => {
            capi.join("libonnxruntime_providers_cuda.so").is_file()
                && capi.join("libonnxruntime_providers_shared.so").is_file()
                && dir_has_prefix(&libs_dir.join("nvidia/cudnn/lib"), "libcudnn.so.9")
                && dir_has_prefix(&libs_dir.join("nvidia/cublas/lib"), "libcublas.so.12")
        }
    }
}

fn cuda_runtime_ready(libs_dir: &Path, pin: CudaRuntimePin) -> bool {
    std::fs::read_to_string(libs_dir.join(".runtime-version"))
        .map(|s| s.trim() == pin.marker())
        .unwrap_or(false)
        && cuda_libs_tree_ready(libs_dir, pin)
}

/// Map a wheel entry to its extraction target (relative path under the
/// cuda-libs root), or None if the entry is not a runtime shared library
/// we keep. Only `onnxruntime/capi/libonnxruntime*.so*` (minus the Python
/// bindings) and `nvidia/<pkg>/lib/*.so*` are extracted.
fn cuda_lib_target(entry_name: &str) -> Option<String> {
    let normalized = entry_name.replace('\\', "/");
    let rel = normalized.trim_start_matches("./");
    if rel.starts_with('/') || rel.split('/').any(|c| c == "..") {
        return None;
    }
    if let Some(rest) = rel.strip_prefix("onnxruntime/capi/") {
        if !rest.is_empty()
            && !rest.contains('/')
            && rest.starts_with("libonnxruntime")
            && rest.contains(".so")
            && !rest.contains("pybind11")
        {
            return Some(rel.to_string());
        }
        return None;
    }
    let parts: Vec<&str> = rel.split('/').collect();
    if parts.len() == 4 && parts[0] == "nvidia" && parts[2] == "lib" && parts[3].contains(".so") {
        return Some(rel.to_string());
    }
    None
}

fn extract_wheel_libs(wheel_path: &Path, dest_root: &Path) -> Result<usize, String> {
    let file = std::fs::File::open(wheel_path).map_err(|e| e.to_string())?;
    let mut archive = zip::ZipArchive::new(file).map_err(|e| e.to_string())?;
    let mut count = 0usize;
    for i in 0..archive.len() {
        let mut entry = archive.by_index(i).map_err(|e| e.to_string())?;
        if entry.is_dir() {
            continue;
        }
        let Some(rel) = entry.name().ok().and_then(|n| cuda_lib_target(&n)) else {
            continue;
        };
        let dest = dest_root.join(&rel);
        if let Some(parent) = dest.parent() {
            std::fs::create_dir_all(parent).map_err(|e| e.to_string())?;
        }
        #[cfg(unix)]
        let is_symlink = entry
            .unix_mode()
            .map(|m| (m & 0o170000) == 0o120000)
            .unwrap_or(false);
        #[cfg(not(unix))]
        let is_symlink = false;
        if is_symlink {
            // Wheel soname links (libcudnn.so.9 -> libcudnn.so.9.24.0.43):
            // only same-directory bare filenames are honoured.
            #[cfg(unix)]
            {
                let mut target = String::new();
                entry
                    .read_to_string(&mut target)
                    .map_err(|e| e.to_string())?;
                let target = target.trim();
                if target.is_empty()
                    || target.contains('/')
                    || target.contains('\\')
                    || target == ".."
                {
                    continue;
                }
                let _ = std::fs::remove_file(&dest);
                std::os::unix::fs::symlink(target, &dest).map_err(|e| e.to_string())?;
                count += 1;
                continue;
            }
            #[cfg(not(unix))]
            continue;
        }
        let mut out = std::fs::File::create(&dest).map_err(|e| e.to_string())?;
        std::io::copy(&mut entry, &mut out).map_err(|e| e.to_string())?;
        drop(out);
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let _ = std::fs::set_permissions(&dest, std::fs::Permissions::from_mode(0o755));
        }
        count += 1;
    }
    Ok(count)
}

fn download_wheel_blocking(
    spec: &WheelSpec,
    dir: &Path,
    on_progress: &dyn Fn(u64),
    cancelled: &dyn Fn() -> bool,
) -> Result<PathBuf, String> {
    let client = reqwest::blocking::Client::builder()
        .redirect(reqwest::redirect::Policy::limited(10))
        .connect_timeout(std::time::Duration::from_secs(30))
        .build()
        .map_err(|e| e.to_string())?;
    let mut resp = client
        .get(spec.url)
        .send()
        .map_err(|e| format!("runtime wheel download failed for {}: {e}", spec.file))?;
    if !resp.status().is_success() {
        return Err(format!(
            "runtime wheel download failed for {}: HTTP {}",
            spec.file,
            resp.status()
        ));
    }
    std::fs::create_dir_all(dir).map_err(|e| e.to_string())?;
    let tmp = dir.join(format!("tmp-{}", spec.file));
    let mut file = std::fs::File::create(&tmp).map_err(|e| e.to_string())?;
    let mut hasher = Sha256::new();
    let mut downloaded: u64 = 0;
    let mut buf = [0u8; 131_072];
    let read_result: Result<(), String> = (|| {
        loop {
            if cancelled() {
                return Err("Cancelled".to_string());
            }
            let n = resp.read(&mut buf).map_err(|e| e.to_string())?;
            if n == 0 {
                break;
            }
            hasher.update(&buf[..n]);
            file.write_all(&buf[..n]).map_err(|e| e.to_string())?;
            downloaded += n as u64;
            on_progress(downloaded);
        }
        Ok(())
    })();
    if let Err(e) = read_result {
        drop(file);
        let _ = std::fs::remove_file(&tmp);
        return Err(e);
    }
    file.sync_all().map_err(|e| e.to_string())?;
    drop(file);
    if downloaded != spec.size {
        let _ = std::fs::remove_file(&tmp);
        return Err(format!(
            "runtime wheel {} incomplete: got {downloaded} of {} bytes",
            spec.file, spec.size
        ));
    }
    let digest = hex::encode(hasher.finalize());
    if digest != spec.sha256 {
        let _ = std::fs::remove_file(&tmp);
        return Err(format!("runtime wheel {} SHA-256 mismatch", spec.file));
    }
    let dest = dir.join(spec.file);
    std::fs::rename(&tmp, &dest).map_err(|e| e.to_string())?;
    Ok(dest)
}

fn cuda_ensure_lock() -> &'static Mutex<()> {
    static LOCK: OnceLock<Mutex<()>> = OnceLock::new();
    LOCK.get_or_init(|| Mutex::new(()))
}

/// Re-exec the current process (same PID) after a short delay so the new
/// loader startup sees the just-downloaded cuda-libs directories in
/// LD_LIBRARY_PATH. No-op on non-unix targets.
pub fn schedule_process_reexec() {
    #[cfg(unix)]
    {
        std::thread::spawn(|| {
            std::thread::sleep(std::time::Duration::from_secs(3));
            let exe =
                std::env::current_exe().unwrap_or_else(|_| PathBuf::from("/app/blombooru-rs"));
            let args: Vec<std::ffi::OsString> = std::env::args_os().collect();
            let mut cmd = std::process::Command::new(&exe);
            if args.len() > 1 {
                cmd.args(&args[1..]);
            }
            use std::os::unix::process::CommandExt;
            let err = cmd.exec();
            tracing::error!("failed to restart process after CUDA runtime change: {err}");
        });
    }
}

/// Remove the installed runtime pack and any download scratch dirs.
/// Returns whether a pack was installed. The caller schedules a re-exec
/// when this returns `true` so the loaded libraries are dropped.
pub fn remove_cuda_runtime(ctx: &TaggerCtx) -> Result<bool, String> {
    let libs = cuda_runtime_dir(ctx);
    let had = libs.exists();
    for d in [
        "cuda-libs",
        "cuda-libs.staging",
        "cuda-libs.wheels-tmp",
        "cuda-libs.old",
    ] {
        let p = ctx.data_dir.join(d);
        if p.exists() {
            std::fs::remove_dir_all(&p)
                .map_err(|e| format!("failed to remove {}: {e}", p.display()))?;
        }
    }
    Ok(had)
}

fn ensure_cuda_runtime_libs_with(
    ctx: &TaggerCtx,
    pin: CudaRuntimePin,
    wheels: &[&WheelSpec],
    on_status: &dyn Fn(Value),
    cancelled: &dyn Fn() -> bool,
    restart_after_download: bool,
) -> Result<(), String> {
    let libs_dir = cuda_runtime_dir(ctx);
    if cuda_runtime_ready(&libs_dir, pin) {
        on_status(json!({"state": "ready", "flavor": pin.id(), "percent": 100.0}));
        return Ok(());
    }
    let _guard = cuda_ensure_lock()
        .lock()
        .map_err(|_| "CUDA runtime lock poisoned".to_string())?;
    if cuda_runtime_ready(&libs_dir, pin) {
        on_status(json!({"state": "ready", "flavor": pin.id(), "percent": 100.0}));
        return Ok(());
    }
    let data_dir = ctx.data_dir.clone();
    std::fs::create_dir_all(&data_dir).map_err(|e| e.to_string())?;
    let staging = data_dir.join("cuda-libs.staging");
    let wheels_tmp = data_dir.join("cuda-libs.wheels-tmp");
    let _ = std::fs::remove_dir_all(&staging);
    let _ = std::fs::remove_dir_all(&wheels_tmp);
    std::fs::create_dir_all(&staging).map_err(|e| e.to_string())?;
    std::fs::create_dir_all(&wheels_tmp).map_err(|e| e.to_string())?;
    let total: u64 = wheels.iter().map(|w| w.size).sum();
    let work: Result<(), String> = (|| {
        let mut cumulative: u64 = 0;
        for spec in wheels {
            if cancelled() {
                return Err("Cancelled".to_string());
            }
            on_status(json!({
                "state": "downloading",
                "flavor": pin.id(),
                "file": spec.file,
                "downloaded_bytes": cumulative,
                "total_bytes": total,
                "percent": if total > 0 { (cumulative as f64 / total as f64 * 100.0).min(99.9) } else { 0.0 },
            }));
            let base = cumulative;
            let wheel = download_wheel_blocking(
                spec,
                &wheels_tmp,
                &|n| {
                    let downloaded = base + n;
                    on_status(json!({
                        "state": "downloading",
                        "flavor": pin.id(),
                        "file": spec.file,
                        "downloaded_bytes": downloaded,
                        "total_bytes": total,
                        "percent": if total > 0 { (downloaded as f64 / total as f64 * 100.0).min(99.9) } else { 0.0 },
                    }));
                },
                cancelled,
            )?;
            if cancelled() {
                return Err("Cancelled".to_string());
            }
            on_status(json!({"state": "extracting", "flavor": pin.id(), "file": spec.file, "percent": 100.0}));
            let extracted = extract_wheel_libs(&wheel, &staging)?;
            let _ = std::fs::remove_file(&wheel);
            if extracted == 0 {
                return Err(format!("runtime wheel {} contained no libraries", spec.file));
            }
            cumulative += spec.size;
        }
        if cancelled() {
            return Err("Cancelled".to_string());
        }
        if !cuda_libs_tree_ready(&staging, pin) {
            return Err("extracted AI runtime is missing required libraries".to_string());
        }
        std::fs::write(staging.join(".runtime-version"), pin.marker())
            .map_err(|e| e.to_string())?;
        Ok(())
    })();
    if let Err(e) = work {
        let _ = std::fs::remove_dir_all(&staging);
        let _ = std::fs::remove_dir_all(&wheels_tmp);
        if cancelled() {
            on_status(json!({"state": "cancelled", "flavor": pin.id()}));
        } else {
            on_status(json!({"state": "error", "flavor": pin.id(), "detail": e}));
        }
        return Err(e);
    }
    let _ = std::fs::remove_dir_all(&wheels_tmp);
    let old = data_dir.join("cuda-libs.old");
    let _ = std::fs::remove_dir_all(&old);
    let had_old = libs_dir.exists();
    if had_old {
        std::fs::rename(&libs_dir, &old).map_err(|e| e.to_string())?;
    }
    if let Err(e) = std::fs::rename(&staging, &libs_dir) {
        if had_old {
            let _ = std::fs::rename(&old, &libs_dir);
        }
        on_status(json!({"state": "error", "flavor": pin.id(), "detail": e.to_string()}));
        return Err(e.to_string());
    }
    if had_old {
        let _ = std::fs::remove_dir_all(&old);
    }
    if restart_after_download {
        on_status(json!({"state": "restarting", "flavor": pin.id(), "percent": 100.0}));
        schedule_process_reexec();
        return Ok(());
    }
    on_status(json!({"state": "ready", "flavor": pin.id(), "percent": 100.0}));
    Ok(())
}

/// Blocking entry point for the admin "download CUDA runtime" action;
/// call via `spawn_blocking`. Progress/terminal states are published via
/// `svc.set_cuda_runtime_status`.
pub fn cuda_runtime_download_blocking(ctx: &TaggerCtx, svc: &TaggerService, pin: CudaRuntimePin) {
    let on_status = |v: Value| svc.set_cuda_runtime_status(v);
    let cancelled = || svc.cuda_runtime_cancel_requested();
    let _ = ensure_cuda_runtime_libs_with(ctx, pin, &pin.wheels(), &on_status, &cancelled, true);
}

#[cfg(test)]
mod cuda_runtime_tests {
    use super::*;
    use std::net::TcpListener;

    fn wheel_zip(entries: &[(&str, &[u8])]) -> Vec<u8> {
        let mut writer = zip::ZipWriter::new(Cursor::new(Vec::new()));
        let options = zip::write::SimpleFileOptions::default()
            .compression_method(zip::CompressionMethod::Stored);
        for (name, bytes) in entries {
            writer.start_file(*name, options).unwrap();
            writer.write_all(bytes).unwrap();
        }
        writer.finish().unwrap().into_inner()
    }

    fn temp_root(tag: &str) -> PathBuf {
        let root =
            std::env::temp_dir().join(format!("blombooru-cuda-test-{tag}-{}", random_hex(6)));
        std::fs::create_dir_all(&root).unwrap();
        root
    }

    #[test]
    fn pin_parse_and_wheel_pins() {
        assert_eq!(
            CudaRuntimePin::parse("latest"),
            Some(CudaRuntimePin::Latest)
        );
        assert_eq!(
            CudaRuntimePin::parse(" Legacy "),
            Some(CudaRuntimePin::Legacy)
        );
        assert_eq!(CudaRuntimePin::parse("cpu"), Some(CudaRuntimePin::Cpu));
        assert_eq!(CudaRuntimePin::parse(""), None);
        let cpu = CudaRuntimePin::Cpu.wheels();
        let latest = CudaRuntimePin::Latest.wheels();
        let legacy = CudaRuntimePin::Legacy.wheels();
        assert_eq!(cpu.len(), 1);
        assert_eq!(cpu[0].sha256, WHEEL_ORT_CPU.sha256);
        assert_eq!(CudaRuntimePin::Cpu.total_bytes(), 17_370_357);
        assert_eq!(latest.len(), 8);
        assert_eq!(legacy.len(), 8);
        assert!(latest[0].file.contains("1.23.2"));
        assert!(legacy[0].file.contains("1.22.0"));
        assert_eq!(latest[1].sha256, WHEEL_CUDNN_LATEST.sha256);
        assert_eq!(legacy[1].sha256, WHEEL_CUDNN_LEGACY.sha256);
        assert_eq!(latest[2].sha256, legacy[2].sha256);
        assert_eq!(latest.iter().map(|w| w.size).sum::<u64>(), 2_082_809_718);
        assert_eq!(legacy.iter().map(|w| w.size).sum::<u64>(), 1_973_164_116);
        assert_eq!(CudaRuntimePin::Latest.total_bytes(), 2_082_809_718);
    }

    #[test]
    fn cuda_lib_target_cases() {
        let some = |s: &str| Some(s.to_string());
        assert_eq!(
            cuda_lib_target("onnxruntime/capi/libonnxruntime.so.1.23.2"),
            some("onnxruntime/capi/libonnxruntime.so.1.23.2")
        );
        assert_eq!(
            cuda_lib_target("onnxruntime/capi/libonnxruntime_providers_cuda.so"),
            some("onnxruntime/capi/libonnxruntime_providers_cuda.so")
        );
        assert_eq!(
            cuda_lib_target(
                "onnxruntime/capi/onnxruntime_pybind11_state.cpython-312-x86_64-linux-gnu.so"
            ),
            None
        );
        assert_eq!(cuda_lib_target("onnxruntime/__init__.py"), None);
        assert_eq!(
            cuda_lib_target("nvidia/cudnn/lib/libcudnn.so.9"),
            some("nvidia/cudnn/lib/libcudnn.so.9")
        );
        assert_eq!(
            cuda_lib_target("nvidia/cublas/lib/libcublasLt.so.12"),
            some("nvidia/cublas/lib/libcublasLt.so.12")
        );
        assert_eq!(cuda_lib_target("nvidia/cudnn/include/cudnn.h"), None);
        assert_eq!(cuda_lib_target("nvidia/cudnn/bin/ptxas"), None);
        assert_eq!(cuda_lib_target("../evil/libonnxruntime.so"), None);
        assert_eq!(cuda_lib_target("onnxruntime/capi/../../evil.so"), None);
        assert_eq!(cuda_lib_target("/abs/libonnxruntime.so"), None);
    }

    #[test]
    fn ensure_downloads_extracts_and_then_skips() {
        let ort_zip = wheel_zip(&[
            (
                "onnxruntime/capi/libonnxruntime.so.1.23.2",
                b"ORTLIB".as_slice(),
            ),
            (
                "onnxruntime/capi/libonnxruntime_providers_cuda.so",
                b"PROVIDER".as_slice(),
            ),
            (
                "onnxruntime/capi/libonnxruntime_providers_shared.so",
                b"SHARED".as_slice(),
            ),
            (
                "onnxruntime/capi/onnxruntime_pybind11_state.so",
                b"SKIP".as_slice(),
            ),
            ("onnxruntime/__init__.py", b"SKIP".as_slice()),
        ]);
        let nv_zip = wheel_zip(&[
            (
                "nvidia/cudnn/lib/libcudnn.so.9.24.0.43",
                b"CUDNN".as_slice(),
            ),
            ("nvidia/cublas/lib/libcublas.so.12", b"CUBLAS".as_slice()),
            ("nvidia/cudnn/include/cudnn.h", b"SKIP".as_slice()),
        ]);
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        let routes: Vec<(String, Vec<u8>)> = vec![
            ("ort.whl".into(), ort_zip.clone()),
            ("nv.whl".into(), nv_zip.clone()),
        ];
        let server = std::thread::spawn(move || {
            for _ in 0..routes.len() {
                let (mut stream, _) = listener.accept().unwrap();
                let mut req: Vec<u8> = Vec::new();
                let mut buf = [0u8; 1024];
                while !req.windows(4).any(|w| w == b"\r\n\r\n") {
                    let n = stream.read(&mut buf).unwrap();
                    if n == 0 {
                        break;
                    }
                    req.extend_from_slice(&buf[..n]);
                }
                let text = String::from_utf8_lossy(&req);
                let body = if text.contains("ort.whl") {
                    &routes[0].1
                } else {
                    &routes[1].1
                };
                let head = format!(
                    "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                    body.len()
                );
                stream.write_all(head.as_bytes()).unwrap();
                stream.write_all(body).unwrap();
                stream.flush().unwrap();
            }
        });
        let leak = |s: String| -> &'static str { Box::leak(s.into_boxed_str()) };
        let spec = |file: &str, url: String, bytes: &[u8]| WheelSpec {
            file: leak(file.to_string()),
            url: leak(url),
            sha256: leak(hex::encode(Sha256::digest(bytes))),
            size: bytes.len() as u64,
        };
        let s1 = spec(
            "ort.whl",
            format!("http://127.0.0.1:{port}/ort.whl"),
            &ort_zip,
        );
        let s2 = spec("nv.whl", format!("http://127.0.0.1:{port}/nv.whl"), &nv_zip);
        let root = temp_root("ensure");
        let ctx = TaggerCtx {
            models_dir: root.join("models"),
            custom_models_dir: root.join("custom"),
            data_dir: root.join("data"),
        };
        let wheels: [&WheelSpec; 2] = [&s1, &s2];
        ensure_cuda_runtime_libs_with(
            &ctx,
            CudaRuntimePin::Latest,
            &wheels,
            &|_| {},
            &|| false,
            false,
        )
        .unwrap();
        server.join().unwrap();
        let libs = cuda_runtime_dir(&ctx);
        assert!(libs
            .join("onnxruntime/capi/libonnxruntime_providers_cuda.so")
            .is_file());
        assert_eq!(
            std::fs::read(libs.join("nvidia/cudnn/lib/libcudnn.so.9.24.0.43")).unwrap(),
            b"CUDNN"
        );
        assert!(!libs.join("onnxruntime/__init__.py").exists());
        assert!(!libs
            .join("onnxruntime/capi/onnxruntime_pybind11_state.so")
            .exists());
        assert_eq!(
            std::fs::read_to_string(libs.join(".runtime-version")).unwrap(),
            CudaRuntimePin::Latest.marker()
        );
        assert_eq!(cuda_installed_flavor(&libs), Some("latest"));
        // Second call: ready, performs no further downloads.
        ensure_cuda_runtime_libs_with(
            &ctx,
            CudaRuntimePin::Latest,
            &wheels,
            &|_| {},
            &|| false,
            false,
        )
        .unwrap();
        assert_eq!(cuda_runtime_dir(&ctx), libs);
        assert!(remove_cuda_runtime(&ctx).unwrap());
        assert!(!libs.exists());
        let _ = std::fs::remove_dir_all(&root);
    }
}

fn cuda_provider_available() -> bool {
    use ort::ep::ExecutionProvider;
    matches!(
        <ort::ep::CUDA as ExecutionProvider>::is_available(),
        Ok(true)
    )
}

/// Whether an NVIDIA GPU device node is visible (CDI/nvidia-container
/// passthrough creates /dev/nvidia0 etc.; bare-metal driver does too).
/// ONNX Runtime will happily register the CUDA EP and then silently run
/// ops on CPU when no device exists, so `device=cuda` gates on this to
/// fail loud instead.
fn cuda_device_visible() -> bool {
    #[cfg(target_os = "linux")]
    {
        if let Ok(rd) = std::fs::read_dir("/dev") {
            for e in rd.flatten() {
                let name = e.file_name();
                let name = name.to_string_lossy();
                let rest = name.strip_prefix("nvidia").unwrap_or("");
                if !rest.is_empty() && rest.chars().all(|c| c.is_ascii_digit()) {
                    return true;
                }
            }
        }
        false
    }
    #[cfg(not(target_os = "linux"))]
    {
        false
    }
}

/// Whether the CPU memory arena should be enabled. The arena greatly speeds
/// up repeated CPU inference but its blocks are retained for the life of the
/// session, inflating RSS on memory-constrained hosts. On the CUDA path the
/// CPU arena only serves fallback/IO ops, so it defaults off there;
/// `BLOMBOORU_WD_TAGGER_CPU_ARENA=1|0` overrides either way.
fn cpu_arena_enabled(cuda_primary: bool) -> bool {
    match std::env::var("BLOMBOORU_WD_TAGGER_CPU_ARENA")
        .unwrap_or_default()
        .trim()
        .to_lowercase()
        .as_str()
    {
        "1" | "true" | "yes" | "on" => true,
        "0" | "false" | "no" | "off" => false,
        _ => !cuda_primary,
    }
}

/// Pure thread-count clamp (testable without touching the process env):
/// explicit value wins, otherwise all cores up to a cap of 8 so a many-core
/// host does not spawn dozens of ORT threads with per-thread buffers.
fn ort_intra_threads(parallelism: usize, env_val: Option<&str>) -> usize {
    if let Some(v) = env_val {
        if let Ok(n) = v.trim().parse::<usize>() {
            if n >= 1 {
                return n.min(64);
            }
        }
    }
    parallelism.clamp(1, 8)
}

fn ort_threads() -> usize {
    let p = std::thread::available_parallelism()
        .map(|n| n.get())
        .unwrap_or(4);
    ort_intra_threads(
        p,
        std::env::var("BLOMBOORU_WD_TAGGER_THREADS").ok().as_deref(),
    )
}

/// Resolves execution providers honoring BLOMBOORU_WD_TAGGER_DEVICE.
/// `cuda` with no CUDA provider is a hard error (fail loud, no fallback).
/// The boolean is whether CUDA is the primary provider.
fn resolve_providers() -> Result<(Vec<ort::ep::ExecutionProviderDispatch>, String, bool), String> {
    use ort::ep::ArenaExtendStrategy;
    let cpu = |arena: bool| ort::ep::CPU::default().with_arena_allocator(arena).build();
    match device_pref() {
        DevicePref::Cpu => Ok((
            vec![cpu(cpu_arena_enabled(false))],
            "CPUExecutionProvider".into(),
            false,
        )),
        DevicePref::Cuda => {
            if !cuda_provider_available() {
                return Err(
                    "BLOMBOORU_WD_TAGGER_DEVICE=cuda was set, but this ONNX Runtime build has no \
                     CUDAExecutionProvider. Download the CUDA runtime in Admin -> AI Tagger (or install onnxruntime-gpu)."
                        .into(),
                );
            }
            if !cuda_device_visible() {
                return Err(
                    "BLOMBOORU_WD_TAGGER_DEVICE=cuda was set, but no NVIDIA GPU device is visible \
                     (/dev/nvidia* not present). Refusing to silently fall back to CPU."
                        .into(),
                );
            }
            let cuda = ort::ep::CUDA::default()
                .with_device_id(0)
                .with_arena_extend_strategy(ArenaExtendStrategy::SameAsRequested)
                .with_conv_algorithm_search(ort::ep::cuda::ConvAlgorithmSearch::Heuristic)
                .build()
                .error_on_failure();
            Ok((
                vec![cuda, cpu(cpu_arena_enabled(true))],
                "CUDAExecutionProvider".into(),
                true,
            ))
        }
        DevicePref::Auto => {
            if cuda_provider_available() && cuda_device_visible() {
                let cuda = ort::ep::CUDA::default()
                    .with_device_id(0)
                    .with_arena_extend_strategy(ArenaExtendStrategy::SameAsRequested)
                    .with_conv_algorithm_search(ort::ep::cuda::ConvAlgorithmSearch::Heuristic)
                    .build()
                    .error_on_failure();
                Ok((
                    vec![cuda, cpu(cpu_arena_enabled(true))],
                    "CUDAExecutionProvider".into(),
                    true,
                ))
            } else {
                Ok((
                    vec![cpu(cpu_arena_enabled(false))],
                    "CPUExecutionProvider".into(),
                    false,
                ))
            }
        }
    }
}

fn build_session(model_path: &Path, cpu_only: bool) -> Result<ort::session::Session, String> {
    let env = ort_env()?;
    let (providers, _name, _cuda) = if cpu_only {
        (
            vec![ort::ep::CPU::default()
                .with_arena_allocator(cpu_arena_enabled(false))
                .build()],
            "CPUExecutionProvider".to_string(),
            false,
        )
    } else {
        resolve_providers()?
    };
    build_session_with_providers(env, model_path, &providers)
}

fn build_session_with_providers(
    env: &ort::environment::Environment,
    model_path: &Path,
    providers: &[ort::ep::ExecutionProviderDispatch],
) -> Result<ort::session::Session, String> {
    let builder = ort::session::Session::builder(env)
        .map_err(|e| e.to_string())?
        // `ort` defaults new session options to auto EP selection
        // (`MaxEfficiency` -> prefer NPU). ORT 1.22 (the legacy runtime pack)
        // crashes in that path when no EP devices are registered, and we
        // register every provider explicitly below. Disable auto-selection.
        .with_auto_device(ort::session::builder::AutoDevicePolicy::PreferCPU)
        .map_err(|e| e.to_string())?;
    let mut builder = builder
        .with_execution_providers(providers)
        .map_err(|e| e.to_string())?
        .with_optimization_level(ort::session::builder::GraphOptimizationLevel::All)
        .unwrap_or_else(|e| e.recover())
        // Upstream parity (Python `_get_session_options`): sequential
        // execution + memory pattern. The memory pattern lets ORT pre-plan
        // buffer reuse instead of allocating fresh arenas per run, and
        // sequential execution keeps a single inference stream (our
        // inference lock already serializes runs, so parallel graph
        // execution would only multiply live buffers).
        .with_memory_pattern(true)
        .unwrap_or_else(|e| e.recover())
        .with_parallel_execution(false)
        .unwrap_or_else(|e| e.recover());
    let threads = ort_threads();
    builder = builder
        .with_intra_threads(threads)
        .unwrap_or_else(|e| e.recover())
        .with_inter_threads(1)
        .unwrap_or_else(|e| e.recover());
    builder
        .commit_from_file(model_path)
        .map_err(|e| format!("failed to load ONNX model '{}': {e}", model_path.display()))
}

#[derive(Debug, Clone)]
pub struct SessionMeta {
    pub input_name: String,
    pub input_shape: Vec<i64>,
    pub input_is_f16: bool,
    pub is_nchw: bool,
    pub static_spatial_size: Option<i64>,
    pub detected_size: i64,
    pub fixed_batch_one: bool,
    pub outputs: Vec<Value>,
}

fn inspect_session(sess: &ort::session::Session) -> Result<SessionMeta, String> {
    let inputs = sess.inputs();
    if inputs.is_empty() {
        return Err("ONNX model defines no input tensors".into());
    }
    let outputs_slice = sess.outputs();
    if outputs_slice.is_empty() {
        return Err("ONNX model defines no output tensors".into());
    }
    let in0 = &inputs[0];
    let shape: Vec<i64> = in0
        .dtype()
        .tensor_shape()
        .map(|s| s.iter().copied().collect())
        .unwrap_or_default();
    let input_is_f16 = in0.dtype().tensor_type() == Some(ort::value::TensorElementType::Float16);
    let is_nchw = shape.len() == 4 && shape[1] == 3;
    let static_spatial_size = if is_nchw {
        let h = shape.get(2).copied().filter(|d| *d > 0);
        let w = shape.get(3).copied().filter(|d| *d > 0);
        h.or(w)
    } else {
        let h = shape.get(1).copied().filter(|d| *d > 0);
        let w = shape.get(2).copied().filter(|d| *d > 0);
        h.or(w)
    };
    let detected_size = static_spatial_size.unwrap_or(if is_nchw { 1008 } else { 448 });
    let fixed_batch_one = shape.first().copied() == Some(1);
    let outputs: Vec<Value> = outputs_slice
        .iter()
        .enumerate()
        .map(|(i, o)| {
            let oshape: Vec<Value> = o
                .dtype()
                .tensor_shape()
                .map(|s| {
                    s.iter()
                        .map(|d| if *d >= 0 { json!(*d) } else { json!("dynamic") })
                        .collect()
                })
                .unwrap_or_default();
            json!({
                "index": i,
                "name": o.name(),
                "shape": oshape,
                "type": o.dtype().tensor_type().map(|t| format!("{t:?}")).unwrap_or_default(),
            })
        })
        .collect();
    Ok(SessionMeta {
        input_name: in0.name().to_string(),
        input_shape: shape,
        input_is_f16,
        is_nchw,
        static_spatial_size,
        detected_size,
        fixed_batch_one,
        outputs,
    })
}

fn shape_to_value(shape: &[i64]) -> Vec<Value> {
    shape
        .iter()
        .map(|d| if *d >= 0 { json!(*d) } else { json!("dynamic") })
        .collect()
}

// ---------------------------------------------------------------------------
// Model resolution: HF cache, custom models, descriptors
// ---------------------------------------------------------------------------

fn hf_repo_dir(models_dir: &Path, repo_id: &str) -> PathBuf {
    models_dir.join(format!("models--{}", repo_id.replace('/', "--")))
}

fn non_empty_file(p: &Path) -> bool {
    std::fs::metadata(p)
        .map(|m| m.is_file() && m.len() > 0)
        .unwrap_or(false)
}

pub fn find_repo_file(models_dir: &Path, repo_id: &str, filename: &str) -> Option<PathBuf> {
    let repo_dir = hf_repo_dir(models_dir, repo_id);
    let snapshots = repo_dir.join("snapshots");
    // HF cache layout: snapshots/<commit>/<file>. Prefer the snapshot named
    // by refs/main when present so a stale older snapshot does not win by
    // directory-iteration order.
    let preferred = std::fs::read_to_string(repo_dir.join("refs").join("main"))
        .ok()
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty());
    if let Some(sha) = preferred.as_deref() {
        let cand = snapshots.join(sha).join(filename);
        if non_empty_file(&cand) {
            return Some(cand);
        }
    }
    if let Ok(rd) = std::fs::read_dir(&snapshots) {
        let mut dirs: Vec<PathBuf> = rd
            .flatten()
            .map(|e| e.path().join(filename))
            .filter(|p| non_empty_file(p))
            .collect();
        // Deterministic choice when several snapshots carry the file.
        dirs.sort();
        if let Some(p) = dirs.into_iter().next() {
            return Some(p);
        }
    }
    // Repo-scoped direct layouts tolerated for manually staged models:
    //   data/models/models--<owner>--<repo>/<file>   (hf_repo_dir)
    //   data/models/<owner>--<repo>/<file>
    // The bare `data/models/<file>` layout is deliberately NOT accepted:
    // a shared `model.onnx` at the models root cannot be attributed to any
    // one model and previously made every built-in model report itself
    // downloaded. Upstream (try_to_load_from_cache) likewise only accepts
    // the HF cache layout.
    [
        repo_dir.join(filename),
        models_dir.join(repo_id.replace('/', "--")).join(filename),
    ]
    .into_iter()
    .find(|cand| non_empty_file(cand))
}

pub fn repo_downloaded(models_dir: &Path, repo_id: &str) -> bool {
    let (files, _, _) = repo_files(repo_id);
    files
        .iter()
        .all(|f| find_repo_file(models_dir, repo_id, f).is_some())
}

pub fn active_repo_id(ctx: &TaggerCtx, model: &str) -> Option<String> {
    let primary = builtin_repo(model)?;
    if repo_downloaded(&ctx.models_dir, primary) {
        return Some(primary.to_string());
    }
    if let Some((_, legacy)) = LEGACY_MODEL_VARIANTS.iter().find(|(n, _)| *n == model) {
        for lr in *legacy {
            if repo_downloaded(&ctx.models_dir, lr) {
                return Some(lr.to_string());
            }
        }
    }
    Some(primary.to_string())
}

pub fn is_valid_model(ctx: &TaggerCtx, model: &str) -> bool {
    if is_custom_model_id(model) {
        return custom_model_entry(ctx, model).is_some();
    }
    builtin_repo(model).is_some()
}

pub fn is_model_downloaded(ctx: &TaggerCtx, model: &str) -> bool {
    if is_custom_model_id(model) {
        return custom_files_present(ctx, model);
    }
    let Some(primary) = builtin_repo(model) else {
        return false;
    };
    if repo_downloaded(&ctx.models_dir, primary) {
        return true;
    }
    if let Some((_, legacy)) = LEGACY_MODEL_VARIANTS.iter().find(|(n, _)| *n == model) {
        for lr in *legacy {
            if repo_downloaded(&ctx.models_dir, lr) {
                return true;
            }
        }
    }
    false
}

pub fn all_model_ids(ctx: &TaggerCtx) -> Vec<String> {
    let mut ids: Vec<String> = AVAILABLE_MODELS
        .iter()
        .map(|(n, _)| n.to_string())
        .collect();
    ids.extend(custom_model_ids(ctx));
    ids
}

pub fn get_display_name(ctx: &TaggerCtx, model: &str) -> String {
    if is_custom_model_id(model) {
        if let Some(e) = custom_model_entry(ctx, model) {
            if let Some(d) = e.get("display_name").and_then(Value::as_str) {
                if !d.is_empty() {
                    return d.to_string();
                }
            }
        }
    }
    model.to_string()
}

pub fn default_config_for(ctx: &TaggerCtx, model: &str) -> Option<ModelInferenceConfig> {
    if is_custom_model_id(model) {
        return custom_default_config(ctx, model);
    }
    builtin_default_config(model)
}

pub fn effective_config_for(
    ctx: &TaggerCtx,
    wd: &Value,
    model: &str,
) -> Option<ModelInferenceConfig> {
    if is_custom_model_id(model) {
        return custom_effective_config(ctx, model);
    }
    let default = builtin_default_config(model)?;
    let overrides = wd
        .get("model_settings")
        .and_then(Value::as_object)
        .and_then(|m| m.get(model))
        .cloned();
    Some(clamp_model_config(overrides.as_ref(), Some(&default)))
}

pub fn model_download_size_mb(ctx: &TaggerCtx, model: &str) -> Value {
    if is_custom_model_id(model) {
        let b = custom_size_bytes(ctx, model);
        return json!((b as f64 / (1024.0 * 1024.0) * 10.0).round() / 10.0);
    }
    let repo = active_repo_id(ctx, model).unwrap_or_default();
    let bytes = download_size_bytes(model, &repo);
    json!((bytes as f64 / (1024.0 * 1024.0)).round() as i64)
}

pub fn build_model_descriptor(
    ctx: &TaggerCtx,
    wd: &Value,
    model_id: &str,
    current_loaded: Option<&str>,
    svc_fixed_batch: Option<bool>,
) -> Result<Value, String> {
    let is_custom = is_custom_model_id(model_id);
    let (display_name, model_info, repo_id, srank, arank): (
        String,
        Value,
        Option<String>,
        i64,
        i64,
    ) = if is_custom {
        let entry = custom_model_entry(ctx, model_id)
            .ok_or_else(|| format!("Custom model '{model_id}' not found"))?;
        let dn = entry
            .get("display_name")
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
            .unwrap_or(model_id)
            .to_string();
        let mi = entry.get("model_info").cloned().unwrap_or(Value::Null);
        (dn, mi, None, 99, 99)
    } else {
        let repo = active_repo_id(ctx, model_id);
        (
            model_id.to_string(),
            Value::Null,
            repo,
            speed_rank(model_id),
            accuracy_rank(model_id),
        )
    };
    let fixed_batch_one = if let Some(f) = svc_fixed_batch {
        f
    } else if is_custom {
        custom_model_entry(ctx, model_id)
            .and_then(|e| {
                e.get("model_info")
                    .and_then(|m| m.get("fixed_batch_one"))
                    .and_then(Value::as_bool)
            })
            .unwrap_or(false)
    } else {
        model_id == "pixai-tagger-v1.0"
    };
    let default_cfg = default_config_for(ctx, model_id);
    let eff_cfg = effective_config_for(ctx, wd, model_id);
    Ok(json!({
        "id": model_id,
        "name": model_id,
        "display_name": display_name,
        "is_custom": is_custom,
        "repo_id": repo_id,
        "is_downloaded": is_model_downloaded(ctx, model_id),
        "is_loaded": current_loaded == Some(model_id),
        "is_downloading": false,
        "download_size_mb": model_download_size_mb(ctx, model_id),
        "fixed_batch_one": fixed_batch_one,
        "speed_rank": srank,
        "accuracy_rank": arank,
        "default_config": default_cfg.as_ref().map(|c| c.to_value()),
        "effective_config": eff_cfg.as_ref().map(|c| c.to_value()),
        "model_info": model_info,
    }))
}

pub fn build_all_models_list(
    ctx: &TaggerCtx,
    wd: &Value,
    current_loaded: Option<&str>,
    fixed_batch_one: Option<bool>,
) -> Vec<Value> {
    let mut builtin: Vec<Value> = AVAILABLE_MODELS
        .iter()
        .filter_map(|(id, _)| {
            build_model_descriptor(ctx, wd, id, current_loaded, fixed_batch_one).ok()
        })
        .collect();
    builtin.sort_by_key(|m| m.get("accuracy_rank").and_then(Value::as_i64).unwrap_or(99));
    let mut custom: Vec<Value> = custom_model_ids(ctx)
        .iter()
        .filter_map(|id| build_model_descriptor(ctx, wd, id, current_loaded, fixed_batch_one).ok())
        .collect();
    let _ = &mut custom;
    builtin.extend(custom);
    builtin
}

// ---------------------------------------------------------------------------
// Loaded model service
// ---------------------------------------------------------------------------

pub struct LoadedModel {
    pub model_name: String,
    pub provider: String,
    pub session: ort::session::Session,
    pub meta: SessionMeta,
    /// Shared so per-chunk snapshots don't deep-clone 100k+ label strings.
    pub tags: Arc<TagData>,
    /// Adaptive batch size (upstream `_dynamic_batch_size`): starts at 1,
    /// grows on success, backs off after an OOM.
    pub dynamic_batch_size: i64,
    pub oom_encountered: bool,
}

pub struct ServiceInner {
    loaded: Mutex<Option<LoadedModel>>,
    downloads: Mutex<HashMap<String, Arc<DownloadTask>>>,
    /// Status of the last CUDA-runtime download ({state, flavor, percent}).
    cuda_runtime_status: Mutex<Value>,
    /// Set by the cancel endpoint; polled by the download loop.
    cuda_runtime_cancel: AtomicBool,
    /// Serializes whole local-inference pipelines (sample + prepare + run).
    /// Holding it only around `session.run` still lets concurrent requests
    /// pile up decoded images and prepared f32 tensors before queueing on
    /// the run itself, which is how repeated large-model inference blew up
    /// RSS on small hosts.
    inference_lock: Mutex<()>,
    /// Serializes model (re)loads so two concurrent loads cannot each build
    /// a session and double the peak footprint.
    load_lock: Mutex<()>,
    last_used: Mutex<Instant>,
}

pub struct TaggerService {
    inner: Arc<ServiceInner>,
}

impl std::ops::Deref for TaggerService {
    type Target = ServiceInner;
    fn deref(&self) -> &ServiceInner {
        &self.inner
    }
}

pub struct DownloadTask {
    #[allow(dead_code)]
    pub model_name: String,
    pub cancelled: AtomicBool,
    pub listeners: Mutex<Vec<tokio::sync::mpsc::UnboundedSender<Value>>>,
    pub last_progress: Mutex<Option<Value>>,
    pub done: AtomicBool,
}

impl DownloadTask {
    fn new(model_name: &str) -> Self {
        DownloadTask {
            model_name: model_name.to_string(),
            cancelled: AtomicBool::new(false),
            listeners: Mutex::new(Vec::new()),
            last_progress: Mutex::new(None),
            done: AtomicBool::new(false),
        }
    }
    pub fn is_cancelled(&self) -> bool {
        self.cancelled.load(Ordering::SeqCst)
    }
    pub fn notify(&self, event: Value) {
        if event.get("type").and_then(Value::as_str) == Some("progress") {
            *self.last_progress.lock().unwrap() = Some(event.clone());
        }
        let listeners = self.listeners.lock().unwrap().clone();
        for tx in listeners {
            let _ = tx.send(event.clone());
        }
    }
    pub fn subscribe(&self) -> tokio::sync::mpsc::UnboundedReceiver<Value> {
        let (tx, rx) = tokio::sync::mpsc::unbounded_channel();
        if let Some(lp) = self.last_progress.lock().unwrap().clone() {
            let _ = tx.send(lp);
        }
        self.listeners.lock().unwrap().push(tx);
        rx
    }
}

/// Idle-unload timeout in seconds (upstream `BLOMBOORU_WD_TAGGER_IDLE_TIMEOUT`,
/// default 60, 0 disables). Pure parser for testing.
fn idle_timeout_secs(env_val: Option<&str>) -> u64 {
    match env_val {
        Some(v) => v
            .trim()
            .parse::<i64>()
            .map(|n| n.clamp(0, 86400) as u64)
            .unwrap_or(60),
        None => 60,
    }
}

/// Return freed heap pages to the OS after a large session is dropped.
/// Glibc malloc otherwise retains freed arenas, so RSS stays at the
/// session peak long after unload.
fn trim_malloc() {
    #[cfg(all(unix, target_os = "linux"))]
    unsafe {
        extern "C" {
            fn malloc_trim(pad: usize) -> i32;
        }
        let _ = malloc_trim(0);
    }
}

fn idle_timeout() -> u64 {
    idle_timeout_secs(
        std::env::var("BLOMBOORU_WD_TAGGER_IDLE_TIMEOUT")
            .ok()
            .as_deref(),
    )
}

/// Upstream `next_batch_size`: after an OOM grow cautiously (+1), otherwise
/// double up to the configured maximum; fixed-batch-1 models always use 1.
pub fn next_adaptive_batch_size(
    current: i64,
    max_batch: i64,
    oom_encountered: bool,
    fixed_batch_one: bool,
) -> i64 {
    if fixed_batch_one || max_batch <= 1 {
        return 1;
    }
    let current = current.max(1);
    if oom_encountered {
        (current + 1).min(max_batch)
    } else {
        (current * 2).min(max_batch)
    }
}

pub fn oom_retry_batch_size(chunk_len: usize) -> usize {
    (chunk_len / 2).max(1)
}

impl TaggerService {
    pub fn new() -> Self {
        let inner = Arc::new(ServiceInner {
            loaded: Mutex::new(None),
            downloads: Mutex::new(HashMap::new()),
            cuda_runtime_status: Mutex::new(json!({"state": "idle"})),
            cuda_runtime_cancel: AtomicBool::new(false),
            inference_lock: Mutex::new(()),
            load_lock: Mutex::new(()),
            last_used: Mutex::new(Instant::now()),
        });
        // Idle unload watcher (upstream `_reset_idle_timer`/`_unload_model`):
        // drop the session + arenas after the idle timeout so a large model
        // does not squat on RAM/VRAM between tagging requests. Held via Weak
        // so the thread exits with the service.
        let weak: Weak<ServiceInner> = Arc::downgrade(&inner);
        std::thread::spawn(move || loop {
            std::thread::sleep(std::time::Duration::from_secs(1));
            let Some(inner) = weak.upgrade() else {
                break;
            };
            let timeout = idle_timeout();
            if timeout == 0 {
                continue;
            }
            let idle_for = inner
                .last_used
                .lock()
                .map(|t| t.elapsed())
                .unwrap_or_default();
            if idle_for < std::time::Duration::from_secs(timeout) {
                continue;
            }
            // Defer while an inference is running (upstream semantics).
            let Ok(_inference_guard) = inner.inference_lock.try_lock() else {
                continue;
            };
            let taken = inner.loaded.lock().ok().and_then(|mut g| g.take());
            let was_loaded = taken.is_some();
            if was_loaded {
                tracing::info!(
                    "AI tagger idle for {}s; unloading model to free RAM/VRAM",
                    timeout
                );
            }
            drop(taken);
            if was_loaded {
                trim_malloc();
            }
        });
        TaggerService { inner }
    }

    fn touch_idle(&self) {
        if let Ok(mut t) = self.last_used.lock() {
            *t = Instant::now();
        }
    }

    pub fn current_model(&self) -> Option<String> {
        self.loaded
            .lock()
            .unwrap()
            .as_ref()
            .map(|l| l.model_name.clone())
    }

    pub fn is_loaded_model(&self, model: &str) -> bool {
        self.current_model().as_deref() == Some(model)
    }

    pub fn fixed_batch_one(&self) -> Option<bool> {
        self.loaded
            .lock()
            .unwrap()
            .as_ref()
            .map(|l| l.meta.fixed_batch_one)
    }

    pub fn unload_model(&self, model: Option<&str>) -> bool {
        let taken = {
            let mut g = self.loaded.lock().unwrap();
            match g.as_ref() {
                Some(l) if model.map(|m| m == l.model_name).unwrap_or(true) => g.take(),
                _ => None,
            }
        };
        // Session/arena teardown happens outside the lock.
        let was_loaded = taken.is_some();
        drop(taken);
        if was_loaded {
            trim_malloc();
        }
        was_loaded
    }

    pub fn is_downloading(&self, model: &str) -> bool {
        self.downloads
            .lock()
            .unwrap()
            .get(model)
            .map(|t| !t.done.load(Ordering::SeqCst))
            .unwrap_or(false)
    }

    pub fn register_download(&self, model: &str) -> (Arc<DownloadTask>, bool) {
        let mut g = self.downloads.lock().unwrap();
        if let Some(t) = g.get(model) {
            if !t.done.load(Ordering::SeqCst) {
                return (t.clone(), false);
            }
        }
        let t = Arc::new(DownloadTask::new(model));
        g.insert(model.to_string(), t.clone());
        (t, true)
    }

    pub fn unregister_download(&self, model: &str) {
        self.downloads.lock().unwrap().remove(model);
    }

    pub fn set_cuda_runtime_status(&self, value: Value) {
        if let Ok(mut g) = self.cuda_runtime_status.lock() {
            *g = value;
        }
    }

    pub fn cuda_runtime_status(&self) -> Value {
        self.cuda_runtime_status
            .lock()
            .map(|g| g.clone())
            .unwrap_or_else(|_| json!({"state": "unknown"}))
    }

    /// True while a download/extract/restart is in flight (menu shows
    /// progress and a cancel action instead of the flavor choices).
    pub fn cuda_runtime_is_busy(&self) -> bool {
        matches!(
            self.cuda_runtime_status()
                .get("state")
                .and_then(Value::as_str),
            Some("downloading") | Some("extracting") | Some("restarting")
        )
    }

    pub fn cuda_runtime_cancel_requested(&self) -> bool {
        self.cuda_runtime_cancel.load(Ordering::SeqCst)
    }

    pub fn request_cuda_runtime_cancel(&self) {
        self.cuda_runtime_cancel.store(true, Ordering::SeqCst);
    }

    pub fn reset_cuda_runtime_cancel(&self) {
        self.cuda_runtime_cancel.store(false, Ordering::SeqCst);
    }

    pub fn cancel_download(&self, model: &str) {
        if let Some(t) = self.downloads.lock().unwrap().get(model) {
            t.cancelled.store(true, Ordering::SeqCst);
        }
    }

    pub fn cancel_all_downloads(&self) {
        for t in self.downloads.lock().unwrap().values() {
            t.cancelled.store(true, Ordering::SeqCst);
        }
    }

    fn resolve_model_paths(ctx: &TaggerCtx, model: &str) -> Result<(PathBuf, PathBuf), String> {
        if is_custom_model_id(model) {
            let (m, l) = custom_model_paths(ctx, model)?;
            if !m.is_file() || !l.is_file() {
                return Err(format!(
                    "Files for custom model '{model}' are missing on disk."
                ));
            }
            return Ok((m, l));
        }
        let repo = active_repo_id(ctx, model).ok_or_else(|| format!("Unknown model: {model}"))?;
        let (req, mf, lf) = repo_files(&repo);
        let mut paths = HashMap::new();
        for f in &req {
            let p = find_repo_file(&ctx.models_dir, &repo, f)
                .ok_or_else(|| format!("Model '{model}' is not downloaded (missing {f})"))?;
            paths.insert(f.to_string(), p);
        }
        Ok((paths[mf].clone(), paths[lf].clone()))
    }

    /// Blocking load; call via spawn_blocking from async handlers.
    pub fn ensure_loaded_blocking(
        &self,
        ctx: &TaggerCtx,
        wd: &Value,
        model: &str,
    ) -> Result<(), String> {
        // Serialize loads: two concurrent loads would each build a full
        // session (doubling peak memory) and race to install it.
        let _load_guard = self.load_lock.lock().unwrap();
        {
            let g = self.loaded.lock().unwrap();
            if let Some(l) = g.as_ref() {
                if l.model_name == model {
                    drop(g);
                    self.touch_idle();
                    return Ok(());
                }
            }
        }
        let (model_path, label_path) = Self::resolve_model_paths(ctx, model)?;
        let tags = parse_label_data(&label_path)?;
        // When no inference is running, release the previous session (and
        // its arenas) BEFORE building the new one so a model switch never
        // holds two large sessions at once. When inference is running,
        // build first and swap under the loaded lock (which the running
        // inference holds), preserving the old behavior.
        let no_inference = self.inference_lock.try_lock();
        if let Ok(_guard) = &no_inference {
            let old = self.loaded.lock().unwrap().take();
            drop(old);
            let session = build_session(&model_path, false)?;
            let meta = inspect_session(&session)?;
            let provider = resolve_providers()
                .map(|(_, n, _)| n)
                .unwrap_or_else(|_| "CPUExecutionProvider".into());
            let mut g = self.loaded.lock().unwrap();
            *g = Some(LoadedModel {
                model_name: model.to_string(),
                provider,
                session,
                meta,
                tags: Arc::new(tags),
                dynamic_batch_size: 1,
                oom_encountered: false,
            });
        } else {
            drop(no_inference);
            let session = build_session(&model_path, false)?;
            let meta = inspect_session(&session)?;
            let provider = resolve_providers()
                .map(|(_, n, _)| n)
                .unwrap_or_else(|_| "CPUExecutionProvider".into());
            let mut g = self.loaded.lock().unwrap();
            let old = g.replace(LoadedModel {
                model_name: model.to_string(),
                provider,
                session,
                meta,
                tags: Arc::new(tags),
                dynamic_batch_size: 1,
                oom_encountered: false,
            });
            drop(g);
            drop(old);
        }
        self.touch_idle();
        let _ = wd;
        Ok(())
    }

    fn loaded_meta_snapshot(&self, model: &str) -> Result<(SessionMeta, Arc<TagData>, String), String> {
        let g = self.loaded.lock().unwrap();
        let l = g
            .as_ref()
            .ok_or_else(|| "AI tagger model is not loaded".to_string())?;
        if l.model_name != model {
            return Err(format!(
                "Loaded model '{}' does not match requested '{model}'",
                l.model_name
            ));
        }
        Ok((l.meta.clone(), l.tags.clone(), l.provider.clone()))
    }

    /// Effective config adjusted for a loaded session (upstream
    /// `_resolve_loaded_config`): static spatial size wins for built-ins
    /// unless the user explicitly overrode input_size.
    fn resolve_loaded_config(
        &self,
        ctx: &TaggerCtx,
        wd: &Value,
        model: &str,
        cfg_override: Option<&ModelInferenceConfig>,
    ) -> ModelInferenceConfig {
        if let Some(o) = cfg_override {
            return o.clone();
        }
        let mut cfg = effective_config_for(ctx, wd, model).unwrap_or_default();
        if !is_custom_model_id(model) {
            if let Some(l) = self.loaded.lock().unwrap().as_ref() {
                if let Some(ss) = l.meta.static_spatial_size {
                    if ss != cfg.input_size {
                        let saved_has_input_size = wd
                            .get("model_settings")
                            .and_then(Value::as_object)
                            .and_then(|m| m.get(model))
                            .and_then(Value::as_object)
                            .map(|o| o.contains_key("input_size"))
                            .unwrap_or(false);
                        if !saved_has_input_size {
                            cfg = clamp_model_config(Some(&json!({"input_size": ss})), Some(&cfg));
                        }
                    }
                }
            }
        }
        cfg
    }

    fn run_batch(
        &self,
        model: &str,
        cfg: &ModelInferenceConfig,
        batch: &[Vec<f32>],
        dims_without_batch: &[usize],
    ) -> Result<Vec<Vec<f32>>, String> {
        self.touch_idle();
        if batch.is_empty() {
            return Ok(vec![]);
        }
        let mut g = self.loaded.lock().unwrap();
        let l = g
            .as_mut()
            .ok_or_else(|| "AI tagger model is not loaded".to_string())?;
        if l.model_name != model {
            return Err(format!(
                "Loaded model '{}' does not match requested '{model}'",
                l.model_name
            ));
        }
        let per = dims_without_batch.iter().product::<usize>();
        let flat_len = batch.len() * per;
        let mut flat: Vec<f32> = Vec::with_capacity(flat_len);
        for item in batch {
            if item.len() != per {
                return Err(format!(
                    "preprocessed frame has {} values, expected {per}",
                    item.len()
                ));
            }
            flat.extend_from_slice(item);
        }
        let mut shape: Vec<i64> = vec![batch.len() as i64];
        shape.extend(dims_without_batch.iter().map(|d| *d as i64));
        let mut inputs: HashMap<String, ort::value::DynTensor> = HashMap::new();
        if l.meta.input_is_f16 {
            let flat16: Vec<half::f16> = flat.iter().map(|v| half::f16::from_f32(*v)).collect();
            drop(flat);
            let tensor =
                ort::value::Tensor::<half::f16>::from_array((shape, flat16.into_boxed_slice()))
                    .map_err(|e| e.to_string())?;
            inputs.insert(l.meta.input_name.clone(), tensor.upcast());
        } else {
            let tensor = ort::value::Tensor::<f32>::from_array((shape, flat.into_boxed_slice()))
                .map_err(|e| e.to_string())?;
            inputs.insert(l.meta.input_name.clone(), tensor.upcast());
        }
        // Extract into owned rows, then drop the ORT output tensors before
        // chunking copies so raw tensor memory is not held alongside them.
        let (oshape, data): (Vec<i64>, Vec<f32>) = {
            let outputs = l.session.run(inputs).map_err(|e| e.to_string())?;
            let out_idx =
                (cfg.output_index.max(0) as usize).min(l.meta.outputs.len().saturating_sub(1));
            let value = &outputs[out_idx];
            // f32 fast path, f16 fallback (half feature).
            match value.try_extract_tensor::<f32>() {
                Ok((s, d)) => (s.iter().copied().collect(), d.to_vec()),
                Err(e1) => match value.try_extract_tensor::<half::f16>() {
                    Ok((s, d)) => (
                        s.iter().copied().collect(),
                        d.iter().map(|v| v.to_f32()).collect(),
                    ),
                    Err(_) => return Err(format!("unexpected model output type: {e1}")),
                },
            }
        };
        let rows = if oshape.len() == 1 {
            1usize
        } else if oshape.len() >= 2 {
            oshape[0].max(0) as usize
        } else {
            batch.len()
        };
        let cols = data.len().checked_div(rows).unwrap_or(0);
        if cols == 0 {
            return Err("model returned an empty output tensor".into());
        }
        Ok(data.chunks_exact(cols).map(|c| c.to_vec()).collect())
    }

    fn dynamic_batch_for(
        &self,
        model: &str,
        cfg: &ModelInferenceConfig,
        fixed_batch_one: bool,
    ) -> usize {
        if fixed_batch_one || cfg.batch_size <= 1 {
            return 1;
        }
        let dyn_size = self
            .loaded
            .lock()
            .unwrap()
            .as_ref()
            .filter(|l| l.model_name == model)
            .map(|l| l.dynamic_batch_size)
            .unwrap_or(1);
        dyn_size.clamp(1, cfg.batch_size.max(1)) as usize
    }

    fn note_batch_success(
        &self,
        model: &str,
        cfg: &ModelInferenceConfig,
        fixed_batch_one: bool,
        used: usize,
    ) {
        if fixed_batch_one || cfg.batch_size <= 1 {
            return;
        }
        if let Ok(mut g) = self.loaded.lock() {
            if let Some(l) = g.as_mut().filter(|l| l.model_name == model) {
                l.dynamic_batch_size = next_adaptive_batch_size(
                    used as i64,
                    cfg.batch_size,
                    l.oom_encountered,
                    fixed_batch_one,
                );
            }
        }
    }

    fn note_batch_oom(&self, model: &str, halved_to: usize) {
        if let Ok(mut g) = self.loaded.lock() {
            if let Some(l) = g.as_mut().filter(|l| l.model_name == model) {
                l.oom_encountered = true;
                l.dynamic_batch_size = (halved_to.max(1)) as i64;
            }
        }
    }

    /// Runs adaptive batches over `frames`, handing each raw sub-batch to
    /// `on_batch` immediately so callers can postprocess/checkpoint/drop it
    /// instead of retaining every raw row until the end.
    fn infer_batches(
        &self,
        model: &str,
        cfg: &ModelInferenceConfig,
        frames: &[Vec<f32>],
        dims: &[usize],
        fixed_batch_one: bool,
        on_batch: &mut dyn FnMut(Vec<Vec<f32>>),
    ) -> Result<(), String> {
        if frames.is_empty() {
            return Ok(());
        }
        let mut step = self.dynamic_batch_for(model, cfg, fixed_batch_one);
        let mut i = 0usize;
        while i < frames.len() {
            let end = (i + step).min(frames.len());
            match self.run_batch(model, cfg, &frames[i..end], dims) {
                Ok(rows) => {
                    self.note_batch_success(model, cfg, fixed_batch_one, end - i);
                    step = self.dynamic_batch_for(model, cfg, fixed_batch_one);
                    on_batch(rows);
                }
                Err(e) => {
                    let lower = e.to_lowercase();
                    let is_oom = (lower.contains("memory")
                        || lower.contains("alloc")
                        || lower.contains("oom"))
                        && end - i > 1;
                    if !is_oom {
                        return Err(e);
                    }
                    let halved = oom_retry_batch_size(end - i);
                    tracing::warn!(
                        "AI tagger OOM at batch {}, halving to {} and retrying",
                        end - i,
                        halved
                    );
                    self.note_batch_oom(model, halved);
                    let mid = i + (end - i) / 2;
                    self.infer_batches(
                        model,
                        cfg,
                        &frames[i..mid],
                        dims,
                        fixed_batch_one,
                        on_batch,
                    )?;
                    self.infer_batches(
                        model,
                        cfg,
                        &frames[mid..end],
                        dims,
                        fixed_batch_one,
                        on_batch,
                    )?;
                    step = self.dynamic_batch_for(model, cfg, fixed_batch_one).max(1);
                }
            }
            i = end;
        }
        Ok(())
    }

    fn infer_frames(
        &self,
        model: &str,
        cfg: &ModelInferenceConfig,
        frames: &[Vec<f32>],
        dims: &[usize],
        fixed_batch_one: bool,
    ) -> Result<Vec<Vec<f32>>, String> {
        let mut out: Vec<Vec<f32>> = Vec::with_capacity(frames.len());
        self.infer_batches(model, cfg, frames, dims, fixed_batch_one, &mut |rows| {
            out.extend(rows);
        })?;
        Ok(out)
    }
}

// ---------------------------------------------------------------------------
// Predicted tags
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, Serialize)]
pub struct PredictedTag {
    pub name: String,
    pub category: String,
    pub confidence: f64,
    pub rating: String,
}

impl PredictedTag {
    pub fn new(name: &str, category: &str, confidence: f64) -> Self {
        PredictedTag {
            name: name.to_string(),
            category: category.to_string(),
            confidence,
            rating: "none".into(),
        }
    }
    pub fn to_value(&self) -> Value {
        json!({
            "name": self.name,
            "category": self.category,
            "confidence": self.confidence,
            "rating": self.rating,
        })
    }
}

fn stable_sigmoid(x: f64) -> f64 {
    if x >= 0.0 {
        1.0 / (1.0 + (-x).exp())
    } else {
        let e = x.exp();
        e / (1.0 + e)
    }
}

/// Returns (probs, resolved_activation).
pub fn apply_output_postprocessing(
    raw: &[f32],
    output_activation: &str,
    temperature: f64,
) -> (Vec<f32>, String) {
    let temp = temperature.max(0.05);
    let act = output_activation.to_lowercase();
    let resolved = if act == "auto" {
        if !raw.is_empty() {
            let (minv, maxv) = raw
                .iter()
                .fold((f32::INFINITY, f32::NEG_INFINITY), |(mn, mx), v| {
                    (mn.min(*v), mx.max(*v))
                });
            if minv < -1e-4 || maxv > 1.0 + 1e-4 {
                "sigmoid"
            } else {
                "none"
            }
        } else {
            "none"
        }
    } else if act == "sigmoid" {
        "sigmoid"
    } else {
        "none"
    };
    if resolved == "sigmoid" {
        let probs: Vec<f32> = raw
            .iter()
            .map(|v| stable_sigmoid((*v as f64) / temp) as f32)
            .collect();
        return (probs, resolved.into());
    }
    if (temp - 1.0).abs() < 1e-6 {
        return (raw.to_vec(), resolved.into());
    }
    let probs: Vec<f32> = raw
        .iter()
        .map(|v| {
            let clipped = (*v as f64).clamp(1e-7, 1.0 - 1e-7);
            stable_sigmoid((clipped / (1.0 - clipped)).ln() / temp) as f32
        })
        .collect();
    (probs, resolved.into())
}

pub fn extract_tags_from_scores(
    tag_data: &TagData,
    scores: &[f32],
    general_threshold: f64,
    character_threshold: f64,
    hide_rating_tags: bool,
    character_tags_first: bool,
) -> Vec<PredictedTag> {
    let specs: Vec<(&str, f64, bool)> = {
        let mut v = vec![
            ("character", character_threshold, false),
            ("copyright", general_threshold, false),
            ("artist", general_threshold, false),
            ("general", general_threshold, false),
            ("meta", general_threshold, false),
        ];
        if !hide_rating_tags {
            v.push(("rating", 0.5, true));
        }
        v
    };
    let mut grouped: HashMap<&str, Vec<PredictedTag>> = HashMap::new();
    for (category, threshold, strict_gt) in &specs {
        let mut cat_tags: Vec<PredictedTag> = Vec::new();
        for idx in tag_data.indices_for(category) {
            if idx >= scores.len() || tag_data.names[idx].is_empty() {
                continue;
            }
            let s = scores[idx] as f64;
            let keep = if *strict_gt {
                s > *threshold
            } else {
                s >= *threshold
            };
            if keep {
                cat_tags.push(PredictedTag::new(&tag_data.names[idx], category, s));
            }
        }
        if !cat_tags.is_empty() {
            grouped.insert(category, cat_tags);
        }
    }
    if character_tags_first {
        let mut out = Vec::new();
        for (category, _, _) in &specs {
            if let Some(mut t) = grouped.remove(category) {
                t.sort_by(|a, b| {
                    b.confidence
                        .partial_cmp(&a.confidence)
                        .unwrap_or(std::cmp::Ordering::Equal)
                });
                out.extend(t);
            }
        }
        return out;
    }
    let mut out: Vec<PredictedTag> = grouped.into_values().flatten().collect();
    out.sort_by(|a, b| {
        b.confidence
            .partial_cmp(&a.confidence)
            .unwrap_or(std::cmp::Ordering::Equal)
    });
    out
}

pub fn extract_top_raw_tags(tag_data: &TagData, scores: &[f32], limit: usize) -> Vec<PredictedTag> {
    let n = tag_data.names.len().min(scores.len());
    if n == 0 || limit == 0 {
        return vec![];
    }
    let mut idxs: Vec<usize> = (0..n).collect();
    idxs.sort_by(|a, b| {
        scores[*b]
            .partial_cmp(&scores[*a])
            .unwrap_or(std::cmp::Ordering::Equal)
    });
    idxs.truncate(limit.min(n));
    idxs.iter()
        .filter(|i| !tag_data.names[**i].is_empty())
        .map(|i| {
            let cat = tag_data
                .categories
                .get(*i)
                .cloned()
                .unwrap_or_else(|| "general".into());
            PredictedTag::new(&tag_data.names[*i], &cat, scores[*i] as f64)
        })
        .collect()
}

pub fn required_frame_hits(num_frames: usize, consistency: f64) -> usize {
    (((consistency * num_frames as f64) - 1e-9).ceil() as usize).max(1)
}

fn rating_severity(name: &str) -> Option<i64> {
    let key = name.trim().to_lowercase();
    let key = key.rsplit(':').next().unwrap_or(&key);
    match key {
        "general" | "safe" => Some(0),
        "sensitive" => Some(1),
        "questionable" => Some(2),
        "explicit" => Some(3),
        _ => None,
    }
}

pub fn aggregate_frame_scores(
    tag_data: &TagData,
    scores: &[Vec<f32>],
    general_threshold: f64,
    character_threshold: f64,
    consistency: f64,
    hide_rating_tags: bool,
    character_tags_first: bool,
) -> Vec<PredictedTag> {
    if scores.is_empty() {
        return vec![];
    }
    if scores.len() == 1 {
        return extract_tags_from_scores(
            tag_data,
            &scores[0],
            general_threshold,
            character_threshold,
            hide_rating_tags,
            character_tags_first,
        );
    }
    let num_frames = scores.len();
    let num_scores = scores.iter().map(|s| s.len()).min().unwrap_or(0);
    let min_hits = required_frame_hits(num_frames, consistency);
    let specs: Vec<(&str, f64, usize)> = vec![
        ("character", character_threshold, 1),
        ("copyright", general_threshold, min_hits),
        ("artist", general_threshold, min_hits),
        ("general", general_threshold, min_hits),
        ("meta", general_threshold, min_hits),
    ];
    let mut grouped: HashMap<&str, Vec<PredictedTag>> = HashMap::new();
    for (category, threshold, hits_needed) in &specs {
        let mut cat_tags = Vec::new();
        for idx in tag_data.indices_for(category) {
            if idx >= num_scores || tag_data.names[idx].is_empty() {
                continue;
            }
            let mut hits = 0usize;
            let mut conf_sum = 0f64;
            for frame in scores {
                let s = frame[idx] as f64;
                if s >= *threshold {
                    hits += 1;
                    conf_sum += s;
                }
            }
            if hits >= *hits_needed && hits > 0 {
                cat_tags.push(PredictedTag::new(
                    &tag_data.names[idx],
                    category,
                    conf_sum / hits as f64,
                ));
            }
        }
        if !cat_tags.is_empty() {
            grouped.insert(category, cat_tags);
        }
    }
    if !hide_rating_tags {
        // Most explicit rating scoring >0.5 in any frame.
        let mut best: Option<(i64, f64, usize, f64)> = None;
        for idx in tag_data.indices_for("rating") {
            if idx >= num_scores || tag_data.names[idx].is_empty() {
                continue;
            }
            let mut passed: Vec<f64> = Vec::new();
            let mut peak = f64::NEG_INFINITY;
            for frame in scores {
                let s = frame[idx] as f64;
                peak = peak.max(s);
                if s > 0.5 {
                    passed.push(s);
                }
            }
            if passed.is_empty() {
                continue;
            }
            let sev = rating_severity(&tag_data.names[idx]).unwrap_or(-1);
            let conf = passed.iter().sum::<f64>() / passed.len() as f64;
            let cand = (sev, peak, idx, conf);
            if best.map(|b| (cand.0, cand.1) > (b.0, b.1)).unwrap_or(true) {
                best = Some(cand);
            }
        }
        if let Some((_, _, idx, conf)) = best {
            grouped.insert(
                "rating",
                vec![PredictedTag::new(&tag_data.names[idx], "rating", conf)],
            );
        }
    }
    let order = [
        "character",
        "copyright",
        "artist",
        "general",
        "meta",
        "rating",
    ];
    if character_tags_first {
        let mut out = Vec::new();
        for category in order {
            if let Some(mut t) = grouped.remove(category) {
                t.sort_by(|a, b| {
                    b.confidence
                        .partial_cmp(&a.confidence)
                        .unwrap_or(std::cmp::Ordering::Equal)
                });
                out.extend(t);
            }
        }
        return out;
    }
    let mut out: Vec<PredictedTag> = grouped.into_values().flatten().collect();
    out.sort_by(|a, b| {
        b.confidence
            .partial_cmp(&a.confidence)
            .unwrap_or(std::cmp::Ordering::Equal)
    });
    out
}

// ---------------------------------------------------------------------------
// Multi-frame settings + frame sampling
// ---------------------------------------------------------------------------

#[derive(Debug, Clone)]
pub struct MultiFrameSettings {
    pub enabled: bool,
    pub max_frames: i64,
    pub consistency_percent: i64,
    pub dedup_max_distance: i64,
}

impl MultiFrameSettings {
    pub fn effective_max_frames(&self) -> usize {
        if self.enabled {
            (self.max_frames.clamp(1, 32)) as usize
        } else {
            1
        }
    }
    pub fn consistency(&self) -> f64 {
        self.consistency_percent.clamp(1, 100) as f64 / 100.0
    }
}

pub fn clamp_multi_frame_max_frames(v: Option<&Value>, default: i64) -> i64 {
    clamp_int(v, 1, 32, default)
}

pub fn clamp_multi_frame_consistency(v: Option<&Value>, default: i64) -> i64 {
    clamp_int(v, 1, 100, default)
}

pub fn multi_frame_settings(wd: &Value, dedup_max_distance: i64) -> MultiFrameSettings {
    MultiFrameSettings {
        enabled: wd
            .get("multi_frame_enabled")
            .and_then(Value::as_bool)
            .unwrap_or(true),
        max_frames: clamp_multi_frame_max_frames(wd.get("multi_frame_max_frames"), 12),
        consistency_percent: clamp_multi_frame_consistency(wd.get("multi_frame_consistency"), 30),
        dedup_max_distance: dedup_max_distance.max(0),
    }
}

pub fn target_frame_count(duration_s: Option<f64>, max_frames: usize) -> usize {
    let max_frames = max_frames.clamp(1, 32);
    let k: f64 = match duration_s {
        None => 1.0,
        Some(d) if d <= 0.0 => 1.0,
        Some(d) if d <= 10.0 => 4.0,
        Some(d) if d <= 60.0 => 4.0 + 4.0 * (d - 10.0) / 50.0,
        Some(d) => 8.0 + 2.0 * (d / 60.0).log2(),
    };
    ((k.round() as usize).max(1)).min(max_frames)
}

const VIDEO_EXTS: &[&str] = &[
    "mp4", "mov", "mkv", "webm", "avi", "m4v", "ts", "mts", "m2ts", "flv", "wmv", "mpg", "mpeg",
    "3gp",
];

pub fn is_video_path(path: &Path) -> bool {
    path.extension()
        .map(|e| VIDEO_EXTS.contains(&e.to_string_lossy().to_lowercase().as_str()))
        .unwrap_or(false)
}

fn rgb_dynamic_from_raw(w: u32, h: u32, data: Vec<u8>) -> image::DynamicImage {
    image::RgbImage::from_raw(w, h, data)
        .map(image::DynamicImage::ImageRgb8)
        .unwrap_or_else(|| image::DynamicImage::ImageRgb8(image::RgbImage::new(w, h)))
}

fn flatten_to_rgb(img: &image::DynamicImage) -> image::DynamicImage {
    use image::GenericImageView;
    let (w, h) = img.dimensions();
    if w == 0 || h == 0 {
        return img.clone();
    }
    // Fast paths: full-resolution pixel loops on every prediction path used
    // to run to_rgba8() + a per-pixel float blend even for opaque RGB
    // uploads. Keep the exact same compositing-on-white result, but copy
    // opaque RGBA pixels directly and skip the RGBA round-trip for RGB.
    match img {
        image::DynamicImage::ImageRgb8(_) => return img.clone(),
        image::DynamicImage::ImageRgba8(rgba) => {
            let src: &[u8] = rgba.as_raw();
            let mut dst = vec![0u8; w as usize * h as usize * 3];
            for (d, s) in dst.chunks_exact_mut(3).zip(src.chunks_exact(4)) {
                match s[3] {
                    255 => d.copy_from_slice(&s[..3]),
                    0 => d.copy_from_slice(&[255, 255, 255]),
                    a => {
                        let af = a as f32 / 255.0;
                        let white = 255.0 * (1.0 - af);
                        d[0] = (s[0] as f32 * af + white).round() as u8;
                        d[1] = (s[1] as f32 * af + white).round() as u8;
                        d[2] = (s[2] as f32 * af + white).round() as u8;
                    }
                }
            }
            return rgb_dynamic_from_raw(w, h, dst);
        }
        image::DynamicImage::ImageLuma8(l) => {
            let src: &[u8] = l.as_raw();
            let mut dst = vec![0u8; w as usize * h as usize * 3];
            for (d, &v) in dst.chunks_exact_mut(3).zip(src.iter()) {
                d[0] = v;
                d[1] = v;
                d[2] = v;
            }
            return rgb_dynamic_from_raw(w, h, dst);
        }
        image::DynamicImage::ImageLumaA8(la) => {
            let src: &[u8] = la.as_raw();
            let mut dst = vec![0u8; w as usize * h as usize * 3];
            for (d, s) in dst.chunks_exact_mut(3).zip(src.chunks_exact(2)) {
                let af = s[1] as f32 / 255.0;
                let v = (s[0] as f32 * af + 255.0 * (1.0 - af)).round() as u8;
                d[0] = v;
                d[1] = v;
                d[2] = v;
            }
            return rgb_dynamic_from_raw(w, h, dst);
        }
        _ => {}
    }
    let rgba = img.to_rgba8();
    let src: &[u8] = rgba.as_raw();
    let mut dst = vec![0u8; w as usize * h as usize * 3];
    for (d, s) in dst.chunks_exact_mut(3).zip(src.chunks_exact(4)) {
        let a = s[3] as f32 / 255.0;
        let white = 255.0 * (1.0 - a);
        d[0] = (s[0] as f32 * a + white).round() as u8;
        d[1] = (s[1] as f32 * a + white).round() as u8;
        d[2] = (s[2] as f32 * a + white).round() as u8;
    }
    rgb_dynamic_from_raw(w, h, dst)
}

fn luma_stats(img: &image::DynamicImage) -> (f64, f64) {
    let gray = img.to_luma8();
    let small = image::imageops::resize(&gray, 64, 64, image::imageops::FilterType::Triangle);
    let mut sum = 0f64;
    let mut sumsq = 0f64;
    let mut n = 0f64;
    for p in small.pixels() {
        let v = p[0] as f64;
        sum += v;
        sumsq += v * v;
        n += 1.0;
    }
    if n == 0.0 {
        return (0.0, 0.0);
    }
    let mean = sum / n;
    let var = (sumsq / n - mean * mean).max(0.0);
    (mean, var.sqrt())
}

fn thumb_vec(img: &image::DynamicImage) -> Vec<f32> {
    let gray = img.to_luma8();
    let small = image::imageops::resize(&gray, 32, 32, image::imageops::FilterType::Triangle);
    small.pixels().map(|p| p[0] as f32).collect()
}

fn mean_abs_diff(a: &[f32], b: &[f32]) -> f64 {
    if a.is_empty() || a.len() != b.len() {
        return f64::MAX;
    }
    a.iter()
        .zip(b.iter())
        .map(|(x, y)| (x - y).abs() as f64)
        .sum::<f64>()
        / a.len() as f64
}

fn probe_duration(path: &Path) -> Option<f64> {
    // Short probe: hard 30s cap (sync helper kills the child on timeout).
    let mut cmd = std::process::Command::new("ffmpeg");
    cmd.args(["-hide_banner", "-nostdin", "-i"]).arg(path);
    let out = crate::write::run_sync_with_timeout(&mut cmd, std::time::Duration::from_secs(30))?;
    let text = String::from_utf8_lossy(&out.stderr);
    let idx = text.find("Duration:")?;
    let rest = &text[idx + "Duration:".len()..];
    let parts: Vec<&str> = rest.trim().split(':').collect();
    if parts.len() < 3 {
        return None;
    }
    let h: f64 = parts[0].trim().parse().ok()?;
    let m: f64 = parts[1].trim().parse().ok()?;
    let s_str: String = parts[2]
        .chars()
        .take_while(|c| c.is_ascii_digit() || *c == '.')
        .collect();
    let s: f64 = s_str.parse().ok()?;
    let d = h * 3600.0 + m * 60.0 + s;
    if d > 0.0 {
        Some(d)
    } else {
        None
    }
}

fn extract_video_frame(path: &Path, t: f64) -> Option<image::DynamicImage> {
    // Single-frame extraction: hard 30s cap (sync helper kills on timeout).
    let mut cmd = std::process::Command::new("ffmpeg");
    cmd.args([
        "-hide_banner",
        "-nostdin",
        "-loglevel",
        "error",
        "-threads",
        "2",
        "-ss",
    ])
    .arg(format!("{:.3}", t.max(0.0)))
    .arg("-i")
    .arg(path)
    .args([
        "-map",
        "0:V:0",
        "-frames:v",
        "1",
        "-vf",
        "scale=w='min(768,iw)':h='min(768,ih)':force_original_aspect_ratio=decrease",
        "-f",
        "image2pipe",
        "-c:v",
        "png",
        "pipe:1",
    ]);
    let out = crate::write::run_sync_with_timeout(&mut cmd, std::time::Duration::from_secs(30))?;
    if !out.status.success() || out.stdout.is_empty() {
        return None;
    }
    image::load_from_memory_with_format(&out.stdout, image::ImageFormat::Png).ok()
}

/// Decodes one still image for tagging. Uses the `image` crate first and
/// falls back to ffmpeg's first frame for formats it cannot decode (JPEG XL,
/// HEIC, TIFF, BMP, ...), matching the thumbnail pipeline.
fn decode_still_bytes(path: &Path, bytes: &[u8]) -> Result<image::DynamicImage, String> {
    match image::load_from_memory(bytes) {
        Ok(img) => Ok(flatten_to_rgb(&img)),
        Err(_) => match extract_video_frame(path, 0.0) {
            Some(frame) => Ok(flatten_to_rgb(&frame)),
            None => Err(
                "Could not decode media for tagging (unsupported or corrupted file)".into(),
            ),
        },
    }
}

fn decode_still_file(path: &Path) -> Result<image::DynamicImage, String> {
    let bytes = std::fs::read(path).map_err(|e| format!("could not read media file: {e}"))?;
    decode_still_bytes(path, &bytes)
}

#[allow(dead_code)]
pub fn sample_frames(
    path: &Path,
    max_frames: usize,
    duration_hint: Option<f64>,
    is_video_flag: bool,
) -> Vec<image::DynamicImage> {
    sample_frames_with_timestamps(path, max_frames, duration_hint, is_video_flag).0
}

/// Pure helper: which of `timestamps` remain after `done` checkpointed
/// scores. Returns None when the checkpoint does not line up with the
/// freshly sampled timestamps (caller then ignores the checkpoint).
#[allow(dead_code)]
pub fn checkpoint_remaining_timestamps(
    sampled: &[f64],
    checkpoint_timestamps: &[f64],
    done: usize,
) -> Option<Vec<f64>> {
    if checkpoint_timestamps.len() != sampled.len()
        || checkpoint_timestamps
            .iter()
            .zip(sampled.iter())
            .any(|(a, b)| a != b)
        || done > sampled.len()
    {
        return None;
    }
    Some(sampled[done..].to_vec())
}

/// Extract video frames at the given timestamps with bounded parallelism
/// (each frame is an independent ffmpeg invocation), preserving order.
fn extract_video_frames_parallel(
    path: &Path,
    timestamps: &[f64],
) -> Vec<Option<image::DynamicImage>> {
    if timestamps.is_empty() {
        return Vec::new();
    }
    if timestamps.len() == 1 {
        return vec![extract_video_frame(path, timestamps[0])];
    }
    let workers = timestamps.len().min(4);
    let results: std::sync::Mutex<Vec<Option<image::DynamicImage>>> =
        std::sync::Mutex::new((0..timestamps.len()).map(|_| None).collect());
    let next = std::sync::atomic::AtomicUsize::new(0);
    std::thread::scope(|scope| {
        for _ in 0..workers {
            scope.spawn(|| loop {
                let i = next.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                if i >= timestamps.len() {
                    break;
                }
                let frame = extract_video_frame(path, timestamps[i]);
                results.lock().unwrap()[i] = frame;
            });
        }
    });
    results.into_inner().unwrap()
}

/// Samples frames for tagging: one for stills, evenly spaced distinct
/// content frames for videos / animated GIFs (upstream frame_sampler subset).
/// Also returns the timestamp (seconds; for GIFs the frame index) of each
/// accepted frame, in frame order — the basis for frame checkpoints.
pub fn sample_frames_with_timestamps(
    path: &Path,
    max_frames: usize,
    duration_hint: Option<f64>,
    is_video_flag: bool,
) -> (Vec<image::DynamicImage>, Vec<f64>) {
    let bytes = match std::fs::read(path) {
        Ok(b) => b,
        Err(_) => return (vec![], vec![]),
    };
    let video = is_video_flag || is_video_path(path);
    if video {
        let duration = duration_hint
            .filter(|d| *d > 0.0)
            .or_else(|| probe_duration(path));
        let target = target_frame_count(duration, max_frames);
        let mut timestamps: Vec<f64> = Vec::new();
        match duration {
            Some(d) if d > 0.0 => {
                let (lo, hi) = if d < 1.0 {
                    (0.0, d)
                } else {
                    (d * 0.03, d * 0.97)
                };
                for i in 0..target {
                    timestamps.push(lo + (hi - lo) * (i as f64 + 0.5) / target as f64);
                }
            }
            _ => timestamps.push(0.0),
        }
        let mut accepted: Vec<image::DynamicImage> = Vec::new();
        let mut accepted_ts: Vec<f64> = Vec::new();
        let mut thumbs: Vec<Vec<f32>> = Vec::new();
        let mut fallback: Option<(image::DynamicImage, f64)> = None;
        let extracted = extract_video_frames_parallel(path, &timestamps);
        for (t, frame_opt) in timestamps.iter().zip(extracted.into_iter()) {
            let Some(frame) = frame_opt else {
                continue;
            };
            let frame = flatten_to_rgb(&frame);
            let (mean, std) = luma_stats(&frame);
            if mean < 8.0 || mean > 247.0 || std < 6.0 {
                if fallback.is_none() {
                    fallback = Some((frame, *t));
                }
                continue;
            }
            let th = thumb_vec(&frame);
            if thumbs.iter().any(|o| mean_abs_diff(o, &th) <= 2.0) {
                continue;
            }
            thumbs.push(th);
            accepted.push(frame);
            accepted_ts.push(*t);
            if accepted.len() >= target {
                break;
            }
        }
        if accepted.is_empty() {
            if let Some((f, t)) = fallback {
                return (vec![f], vec![t]);
            }
            if timestamps.first().copied() != Some(0.0) {
                if let Some(f) = extract_video_frame(path, 0.0) {
                    return (vec![flatten_to_rgb(&f)], vec![0.0]);
                }
            }
            return (accepted, accepted_ts);
        }
        return (accepted, accepted_ts);
    }

    // Animated GIF: sample frames evenly.
    let is_gif = path
        .extension()
        .map(|e| e.to_string_lossy().to_lowercase() == "gif")
        .unwrap_or(false);
    if is_gif && max_frames > 1 {
        if let Some(n) = gif_frame_count(&bytes) {
            if n > 1 {
                let target = target_frame_count(Some(n as f64 * 0.1), max_frames).min(n);
                let indices: Vec<usize> = (0..target)
                    .map(|i| (((i as f64 + 0.5) * n as f64 / target as f64) as usize).min(n - 1))
                    .collect();
                let frames = gif_frames_at_indices(&bytes, &indices);
                let mut picked: Vec<image::DynamicImage> = Vec::new();
                let mut picked_ts: Vec<f64> = Vec::new();
                let mut thumbs: Vec<Vec<f32>> = Vec::new();
                for (frame, idx) in frames {
                    let frame = flatten_to_rgb(&frame);
                    let (mean, std) = luma_stats(&frame);
                    if mean < 8.0 || mean > 247.0 || std < 6.0 {
                        continue;
                    }
                    let th = thumb_vec(&frame);
                    if thumbs.iter().any(|o| mean_abs_diff(o, &th) <= 2.0) {
                        continue;
                    }
                    thumbs.push(th);
                    picked.push(frame);
                    picked_ts.push(idx as f64);
                }
                if !picked.is_empty() {
                    return (picked, picked_ts);
                }
                if let Some((f, idx)) = gif_frames_at_indices(&bytes, &[0]).into_iter().next() {
                    return (vec![flatten_to_rgb(&f)], vec![idx as f64]);
                }
            } else if n == 1 {
                if let Some((f, idx)) = gif_frames_at_indices(&bytes, &[0]).into_iter().next() {
                    return (vec![flatten_to_rgb(&f)], vec![idx as f64]);
                }
            }
        }
    }

    match decode_still_bytes(path, &bytes) {
        Ok(img) => (vec![img], vec![0.0]),
        Err(_) => (vec![], vec![]),
    }
}

fn gif_frame_count(bytes: &[u8]) -> Option<usize> {
    use image::AnimationDecoder;
    let decoder = image::codecs::gif::GifDecoder::new(Cursor::new(bytes)).ok()?;
    Some(decoder.into_frames().filter(|f| f.is_ok()).count())
}

/// Decodes only the requested GIF frame indices (transient one frame at a
/// time), instead of materializing every frame of a large GIF.
fn gif_frames_at_indices(bytes: &[u8], indices: &[usize]) -> Vec<(image::DynamicImage, usize)> {
    use image::AnimationDecoder;
    let want: std::collections::HashSet<usize> = indices.iter().copied().collect();
    let mut out = Vec::new();
    if let Ok(decoder) = image::codecs::gif::GifDecoder::new(Cursor::new(bytes)) {
        for (i, frame) in decoder.into_frames().enumerate() {
            if !want.contains(&i) {
                continue;
            }
            if let Ok(f) = frame {
                out.push((image::DynamicImage::ImageRgba8(f.into_buffer()), i));
            }
            if out.len() >= want.len() {
                break;
            }
        }
    }
    out.sort_by_key(|(_, i)| *i);
    out
}

/// Frames for exact timestamps (checkpoint resume): video frames are
/// extracted at each timestamp via ffmpeg, GIF timestamps are frame
/// indices, stills yield their single frame. Returns the timestamps that
/// were actually read, aligned with the frames.
pub fn sample_frames_for_timestamps(
    path: &Path,
    timestamps: &[f64],
    duration_hint: Option<f64>,
    is_video_flag: bool,
) -> (Vec<image::DynamicImage>, Vec<f64>) {
    if timestamps.is_empty() {
        return (vec![], vec![]);
    }
    let video = is_video_flag || is_video_path(path);
    if video {
        let _ = duration_hint;
        let mut frames = Vec::new();
        let mut read_ts = Vec::new();
        let extracted = extract_video_frames_parallel(path, timestamps);
        for (t, frame_opt) in timestamps.iter().zip(extracted.into_iter()) {
            if let Some(f) = frame_opt {
                frames.push(flatten_to_rgb(&f));
                read_ts.push(*t);
            }
        }
        return (frames, read_ts);
    }
    let is_gif = path
        .extension()
        .map(|e| e.to_string_lossy().to_lowercase() == "gif")
        .unwrap_or(false);
    if is_gif {
        let Ok(bytes) = std::fs::read(path) else {
            return (vec![], vec![]);
        };
        let indices: Vec<usize> = timestamps.iter().map(|t| t.max(0.0) as usize).collect();
        let picked = gif_frames_at_indices(&bytes, &indices);
        let frames: Vec<image::DynamicImage> =
            picked.iter().map(|(f, _)| flatten_to_rgb(f)).collect();
        let read_ts: Vec<f64> = picked.iter().map(|(_, i)| *i as f64).collect();
        return (frames, read_ts);
    }
    match std::fs::read(path) {
        Ok(bytes) => match image::load_from_memory(&bytes) {
            Ok(img) => (vec![flatten_to_rgb(&img)], vec![timestamps[0]]),
            Err(_) => (vec![], vec![]),
        },
        Err(_) => (vec![], vec![]),
    }
}

// ---------------------------------------------------------------------------
// Preprocessing (upstream prepare_image)
// ---------------------------------------------------------------------------

fn filter_for(interpolation: &str) -> image::imageops::FilterType {
    match interpolation.to_lowercase().as_str() {
        "bilinear" => image::imageops::FilterType::Triangle,
        "lanczos" => image::imageops::FilterType::Lanczos3,
        _ => image::imageops::FilterType::CatmullRom,
    }
}

/// Returns (flat values, dims without batch). Supports f32 tensors only;
/// f16 inputs are converted by the caller check (models with f16 inputs are
/// fed f32-converted values via upcasting in run_batch when needed — WD/PixAI
/// shipped models are f32; custom f16 handled by tensor conversion below).
pub fn prepare_image(
    img: &image::DynamicImage,
    cfg: &ModelInferenceConfig,
    detected_nchw: bool,
) -> (Vec<f32>, Vec<usize>) {
    let size = (cfg.input_size.max(1)) as u32;
    let layout_nchw = match cfg.input_layout.as_str() {
        "auto" => detected_nchw,
        "nchw" => true,
        _ => false,
    };
    let filter = filter_for(&cfg.interpolation);
    // Callers usually hand us an already-flattened RGB frame (sampling runs
    // flatten_to_rgb); re-flattening used to copy/converts the whole image a
    // second time on every prediction.
    let flattened;
    let rgb: &image::DynamicImage = match img {
        image::DynamicImage::ImageRgb8(_) => img,
        _ => {
            flattened = flatten_to_rgb(img);
            &flattened
        }
    };

    // Resize/pad straight into the final RGB buffer: the old code built a
    // full-resolution padded canvas (e.g. 4000x4000 for a 4000x3000 photo),
    // resized that, then copied the result again via `to_rgb8`.
    let rgb8_owned;
    let rgb8: &image::RgbImage = match rgb.as_rgb8() {
        Some(b) => b,
        None => {
            rgb8_owned = rgb.to_rgb8();
            &rgb8_owned
        }
    };
    let (w, h) = (rgb8.width(), rgb8.height());
    let buf: image::RgbImage = match cfg.resize_mode.as_str() {
        "pad_black" => {
            if w == size && h == size {
                rgb8.clone()
            } else {
                let scale = (size as f64 / h.max(1) as f64).min(size as f64 / w.max(1) as f64);
                let nw = ((w as f64 * scale) as u32).max(1).min(size);
                let nh = ((h as f64 * scale) as u32).max(1).min(size);
                let small = image::imageops::resize(rgb8, nw, nh, filter);
                let mut canvas = image::RgbImage::from_pixel(size, size, image::Rgb([0, 0, 0]));
                let _ = image::GenericImage::copy_from(
                    &mut canvas,
                    &small,
                    (size - nw) / 2,
                    (size - nh) / 2,
                );
                canvas
            }
        }
        "stretch" => {
            if w == size && h == size {
                rgb8.clone()
            } else {
                image::imageops::resize(rgb8, size, size, filter)
            }
        }
        _ => {
            // pad_white: scale the image to fit, then center it on white.
            if w == size && h == size {
                rgb8.clone()
            } else if w == h {
                image::imageops::resize(rgb8, size, size, filter)
            } else {
                let scale = size as f64 / w.max(h).max(1) as f64;
                let nw = ((w as f64 * scale) as u32).max(1).min(size);
                let nh = ((h as f64 * scale) as u32).max(1).min(size);
                let small = image::imageops::resize(rgb8, nw, nh, filter);
                let mut canvas =
                    image::RgbImage::from_pixel(size, size, image::Rgb([255, 255, 255]));
                let _ = image::GenericImage::copy_from(
                    &mut canvas,
                    &small,
                    (size - nw) / 2,
                    (size - nh) / 2,
                );
                canvas
            }
        }
    };

    let sz = size as usize;
    let mut hwc: Vec<f32> = Vec::with_capacity(sz * sz * 3);
    for px in buf.pixels() {
        hwc.push(px[0] as f32);
        hwc.push(px[1] as f32);
        hwc.push(px[2] as f32);
    }
    // Normalization.
    match cfg.normalization.as_str() {
        "zero_to_one" => {
            for v in hwc.iter_mut() {
                *v /= 255.0;
            }
        }
        "minus_one_to_one" => {
            for v in hwc.iter_mut() {
                *v = (*v / 255.0 - 0.5) / 0.5;
            }
        }
        "imagenet" => {
            for chunk in hwc.as_chunks_mut::<3>().0 {
                for c in 0..3 {
                    chunk[c] =
                        (chunk[c] / 255.0 - IMAGENET_MEAN[c] as f32) / IMAGENET_STD[c] as f32;
                }
            }
        }
        "custom" => {
            for chunk in hwc.as_chunks_mut::<3>().0 {
                for c in 0..3 {
                    let stdv = (cfg.norm_std[c] as f32).max(1e-6);
                    chunk[c] = (chunk[c] / 255.0 - cfg.norm_mean[c] as f32) / stdv;
                }
            }
        }
        _ => {}
    }
    // Color space.
    if cfg.color_space == "bgr" {
        for chunk in hwc.as_chunks_mut::<3>().0 {
            chunk.swap(0, 2);
        }
    }
    if layout_nchw {
        let mut chw: Vec<f32> = vec![0.0; sz * sz * 3];
        for i in 0..sz * sz {
            for c in 0..3 {
                chw[c * sz * sz + i] = hwc[i * 3 + c];
            }
        }
        (chw, vec![3, sz, sz])
    } else {
        (hwc, vec![sz, sz, 3])
    }
}

// ---------------------------------------------------------------------------
// Local prediction API (blocking; call via spawn_blocking)
// ---------------------------------------------------------------------------

pub struct PredictParams {
    pub general_threshold: f64,
    pub character_threshold: f64,
    pub hide_rating_tags: bool,
    pub character_tags_first: bool,
    pub config_override: Option<ModelInferenceConfig>,
}

pub struct TestOutcome {
    pub tags: Vec<PredictedTag>,
    pub top_raw_tags: Vec<PredictedTag>,
    pub inference_time_ms: f64,
    pub provider: String,
    pub resolved_activation: String,
    pub warnings: Vec<String>,
    pub raw_count: usize,
}

impl TaggerService {
    #[allow(clippy::too_many_arguments, dead_code)]
    pub fn predict_file_blocking(
        &self,
        ctx: &TaggerCtx,
        wd: &Value,
        model: &str,
        file_path: &Path,
        params: &PredictParams,
        multi: &MultiFrameSettings,
        duration: Option<f64>,
        is_video_flag: bool,
    ) -> Result<Vec<PredictedTag>, String> {
        self.predict_file_blocking_checkpointed(
            ctx,
            wd,
            model,
            file_path,
            params,
            multi,
            duration,
            is_video_flag,
            None,
            &|_, _| {},
            &|_, _| {},
        )
    }

    /// Like `predict_file_blocking`, with frame-checkpoint resume + progress.
    /// `resume` is (timestamps, scores) from a previous interrupted run for
    /// this file; it is only honored when the timestamps match the freshly
    /// sampled ones exactly. `on_progress(frames_done, frames_total)` and
    /// `on_checkpoint(timestamps, scores_so_far)` fire when frames_total > 1:
    /// once before the first remaining batch (with the resumed progress)
    /// and after every inferred batch.
    #[allow(clippy::too_many_arguments)]
    pub fn predict_file_blocking_checkpointed(
        &self,
        ctx: &TaggerCtx,
        wd: &Value,
        model: &str,
        file_path: &Path,
        params: &PredictParams,
        multi: &MultiFrameSettings,
        duration: Option<f64>,
        is_video_flag: bool,
        resume: Option<&(Vec<f64>, Vec<Vec<f32>>)>,
        on_progress: &FrameProgressFn,
        on_checkpoint: &LocalCheckpointFn,
    ) -> Result<Vec<PredictedTag>, String> {
        self.ensure_loaded_blocking(ctx, wd, model)?;
        // Serialize the whole pipeline (sampling + preparing + inference):
        // concurrent requests must not pile up decoded/prepared frames
        // before queueing on the session run.
        let _inference_guard = self.inference_lock.lock().unwrap();
        self.ensure_loaded_blocking(ctx, wd, model)?;
        let (meta, _tags, _) = self.loaded_meta_snapshot(model)?;
        let cfg = self.resolve_loaded_config(ctx, wd, model, params.config_override.as_ref());
        // Resume path (upstream semantics): trust the checkpoint timestamps
        // and extract/preprocess only the remaining frames — completed
        // frames are neither re-extracted nor re-inferred.
        let (frames, sampled_ts, mut all_scores) = match resume {
            Some((cts, cscores)) if cts.len() > 1 && cscores.len() <= cts.len() => {
                let remaining = &cts[cscores.len()..];
                let (f, _read) =
                    sample_frames_for_timestamps(file_path, remaining, duration, is_video_flag);
                (f, cts.clone(), cscores.clone())
            }
            _ => {
                let (f, ts) = sample_frames_with_timestamps(
                    file_path,
                    multi.effective_max_frames(),
                    duration,
                    is_video_flag,
                );
                (f, ts, Vec::new())
            }
        };
        if frames.is_empty() && all_scores.is_empty() {
            // Never report an undecodable file as a successful "no tags"
            // prediction: that made bulk jobs count it as unaffected.
            return Err(
                "Could not decode media for tagging (unsupported or corrupted file)".into(),
            );
        }
        let total_frames = sampled_ts.len() as i64;
        // Consume source images as they are prepared so neither the decoded
        // frames nor the prepared tensors outlive their batch.
        let mut prepared: Vec<Vec<f32>> = Vec::with_capacity(frames.len());
        let mut dims: Vec<usize> = vec![];
        for f in frames {
            let (vals, d) = prepare_image(&f, &cfg, meta.is_nchw);
            dims = d;
            prepared.push(vals);
        }
        if total_frames > 1 {
            on_progress(all_scores.len() as i64, total_frames);
            on_checkpoint(&sampled_ts, &all_scores);
        }
        if !prepared.is_empty() {
            self.infer_and_postprocess_progress(
                model,
                &cfg,
                &prepared,
                &dims,
                meta.fixed_batch_one,
                &mut |batch_probs| {
                    all_scores.extend(batch_probs);
                    if total_frames > 1 {
                        on_progress(all_scores.len() as i64, total_frames);
                        on_checkpoint(&sampled_ts, &all_scores);
                    }
                },
            )?;
        }
        drop(prepared);
        let g = self.loaded.lock().unwrap();
        let l = g.as_ref().ok_or("model unloaded during inference")?;
        Ok(aggregate_frame_scores(
            &l.tags,
            &all_scores,
            params.general_threshold,
            params.character_threshold,
            multi.consistency(),
            params.hide_rating_tags,
            params.character_tags_first,
        ))
    }

    #[allow(dead_code)]
    fn infer_and_postprocess(
        &self,
        model: &str,
        cfg: &ModelInferenceConfig,
        prepared: &[Vec<f32>],
        dims: &[usize],
        fixed_batch_one: bool,
    ) -> Result<(Vec<Vec<f32>>, String), String> {
        let mut all_probs: Vec<Vec<f32>> = Vec::with_capacity(prepared.len());
        let resolved = self.infer_and_postprocess_progress(
            model,
            cfg,
            prepared,
            dims,
            fixed_batch_one,
            &mut |batch_probs| all_probs.extend(batch_probs),
        )?;
        Ok((all_probs, resolved))
    }

    /// Postprocesses each raw batch as it arrives (dropping it right after)
    /// and forwards the probabilities to `on_batch`.
    fn infer_and_postprocess_progress(
        &self,
        model: &str,
        cfg: &ModelInferenceConfig,
        prepared: &[Vec<f32>],
        dims: &[usize],
        fixed_batch_one: bool,
        on_batch: &mut dyn FnMut(Vec<Vec<f32>>),
    ) -> Result<String, String> {
        let mut resolved = "none".to_string();
        self.infer_batches(
            model,
            cfg,
            prepared,
            dims,
            fixed_batch_one,
            &mut |raw_rows| {
                let mut batch_probs: Vec<Vec<f32>> = Vec::with_capacity(raw_rows.len());
                for row in &raw_rows {
                    let (probs, r) =
                        apply_output_postprocessing(row, &cfg.output_activation, cfg.temperature);
                    resolved = r;
                    batch_probs.push(probs);
                }
                on_batch(batch_probs);
            },
        )?;
        Ok(resolved)
    }

    #[allow(clippy::too_many_arguments)]
    pub fn predict_image_test_blocking(
        &self,
        ctx: &TaggerCtx,
        wd: &Value,
        model: &str,
        image: &image::DynamicImage,
        cfg_override: &ModelInferenceConfig,
        general_threshold: f64,
        character_threshold: f64,
        hide_rating_tags: bool,
        character_tags_first: bool,
    ) -> Result<TestOutcome, String> {
        self.ensure_loaded_blocking(ctx, wd, model)?;
        let _inference_guard = self.inference_lock.lock().unwrap();
        self.ensure_loaded_blocking(ctx, wd, model)?;
        let (meta, tag_data, provider) = self.loaded_meta_snapshot(model)?;
        let mut warnings: Vec<String> = Vec::new();
        if meta.fixed_batch_one && cfg_override.batch_size > 1 {
            warnings.push(
                "Model has a static batch dimension of 1; batch_size is capped at 1 during inference."
                    .into(),
            );
        }
        if !meta.outputs.is_empty() && cfg_override.output_index as usize >= meta.outputs.len() {
            warnings.push(format!(
                "Model defines {} output tensor(s); output_index {} was clamped to {}.",
                meta.outputs.len(),
                cfg_override.output_index,
                meta.outputs.len() - 1
            ));
        }
        let started = Instant::now();
        let (vals, dims) = prepare_image(image, cfg_override, meta.is_nchw);
        // Raw run for diagnostics (min/max + resolved activation).
        let raw_rows = self.infer_frames(model, cfg_override, &[vals], &dims, true)?;
        let raw = raw_rows.into_iter().next().unwrap_or_default();
        let raw_min = raw.iter().fold(f32::INFINITY, |a, v| a.min(*v));
        let raw_max = raw.iter().fold(f32::NEG_INFINITY, |a, v| a.max(*v));
        if cfg_override.output_activation == "none"
            && (!raw.is_empty() && (raw_min < -0.01 || raw_max > 1.01))
        {
            warnings.push(format!(
                "Raw model outputs ranged from {raw_min:.3} to {raw_max:.3} (outside [0, 1]) while output_activation is 'none'. Consider using 'sigmoid' or 'auto'."
            ));
        }
        let (probs, resolved) = apply_output_postprocessing(
            &raw,
            &cfg_override.output_activation,
            cfg_override.temperature,
        );
        let tags = extract_tags_from_scores(
            &tag_data,
            &probs,
            general_threshold,
            character_threshold,
            hide_rating_tags,
            character_tags_first,
        );
        let top_raw_tags = extract_top_raw_tags(&tag_data, &probs, 10);
        let raw_count = tags.len();
        Ok(TestOutcome {
            tags,
            top_raw_tags,
            inference_time_ms: (started.elapsed().as_secs_f64() * 1000.0 * 10.0).round() / 10.0,
            provider,
            resolved_activation: resolved,
            warnings,
            raw_count,
        })
    }

    pub fn loaded_model_info(&self, model: &str) -> Option<Value> {
        let g = self.loaded.lock().unwrap();
        let l = g.as_ref()?;
        if l.model_name != model {
            return None;
        }
        Some(json!({
            "input_name": l.meta.input_name,
            "input_shape": shape_to_value(&l.meta.input_shape),
            "input_dtype": if l.meta.input_is_f16 { "float16" } else { "float32" },
            "fixed_batch_one": l.meta.fixed_batch_one,
            "outputs": l.meta.outputs,
            "num_labels": l.tags.num_labels(),
            "label_format": l.tags.label_format,
        }))
    }

    pub fn optimal_batch_size_for(&self, model: &str) -> i64 {
        if self.is_loaded_model(model) {
            if let Some(true) = self.fixed_batch_one() {
                return 1;
            }
        }
        optimal_batch_size(model)
    }
}

// ---------------------------------------------------------------------------
// Blacklist + DB postprocessing (upstream filter_tags / enrich)
// ---------------------------------------------------------------------------

pub fn compile_blacklist(patterns: &[String]) -> Vec<String> {
    // Stored pre-lowered; matching treats '*' as wildcard, '?' as single char.
    patterns.iter().map(|p| p.to_lowercase()).collect()
}

fn blacklist_match(name: &str, patterns_lower: &[String]) -> bool {
    let n = name.to_lowercase();
    patterns_lower.iter().any(|p| wildcard_match(p, &n))
}

fn wildcard_match(pattern: &str, text: &str) -> bool {
    // DP wildcard match: '*' -> any sequence, '?' -> any single char.
    let p: Vec<char> = pattern.chars().collect();
    let t: Vec<char> = text.chars().collect();
    let mut dp = vec![vec![false; t.len() + 1]; p.len() + 1];
    dp[0][0] = true;
    for i in 1..=p.len() {
        if p[i - 1] == '*' {
            dp[i][0] = dp[i - 1][0];
        }
    }
    for i in 1..=p.len() {
        for j in 1..=t.len() {
            dp[i][j] = match p[i - 1] {
                '*' => dp[i - 1][j] || dp[i][j - 1],
                '?' => dp[i - 1][j - 1],
                c => c == t[j - 1] && dp[i - 1][j - 1],
            };
        }
    }
    dp[p.len()][t.len()]
}

pub fn filter_tags_blacklist(
    tags: Vec<PredictedTag>,
    blacklisted_tags: &[String],
    blacklisted_categories: &[String],
) -> Vec<PredictedTag> {
    if blacklisted_tags.is_empty() && blacklisted_categories.is_empty() {
        return tags;
    }
    let patterns = compile_blacklist(blacklisted_tags);
    let cat_set: HashSet<String> = blacklisted_categories
        .iter()
        .map(|c| c.trim().to_lowercase())
        .collect();
    tags.into_iter()
        .filter(|t| {
            if cat_set.contains(&t.category.trim().to_lowercase()) {
                return false;
            }
            !blacklist_match(&t.name, &patterns)
        })
        .collect()
}

/// Preloaded tag/alias/implication tables for post-processing predictions.
/// Backed by the process-wide [`crate::uploads::TagCatalog`] snapshot, which is
/// invalidated on tag writes and expires after a short TTL, so batch
/// prediction no longer reloads the full tag table per chunk (and the
/// implication rules are no longer fetched with two queries per rule).
pub struct TagPostprocessCache {
    catalog: std::sync::Arc<crate::uploads::TagCatalog>,
}

impl TagPostprocessCache {
    pub async fn load(pool: &PgPool) -> Self {
        TagPostprocessCache {
            catalog: crate::uploads::tag_catalog(pool).await,
        }
    }

    /// Postprocess predicted tags against the preloaded DB tables: blacklist
    /// filter, alias resolution (confidence follows the alias max),
    /// implication expansion, category/rating enforcement from DB rows,
    /// blacklist re-filter.
    pub fn apply(
        &self,
        tags: Vec<PredictedTag>,
        blacklisted_tags: &[String],
        blacklisted_categories: &[String],
    ) -> Vec<PredictedTag> {
        let filtered = filter_tags_blacklist(tags, blacklisted_tags, blacklisted_categories);
        if filtered.is_empty() {
            return filtered;
        }
        let mut conf_map: HashMap<String, f64> = HashMap::new();
        for t in &filtered {
            let key = t.name.trim().to_lowercase();
            let e = conf_map.entry(key).or_insert(t.confidence);
            *e = e.max(t.confidence);
        }
        let norm_rating = |r: Option<&str>| -> String {
            match r.map(|s| s.trim().to_lowercase()).as_deref() {
                Some("safe") | Some("questionable") | Some("explicit") => {
                    r.map(|s| s.trim().to_lowercase()).unwrap()
                }
                _ => "none".into(),
            }
        };

        let mut result: Vec<PredictedTag> = Vec::new();
        let mut seen_ids: HashSet<i32> = HashSet::new();
        let mut resolved_conf: HashMap<String, f64> = HashMap::new();
        for (raw_name, conf) in &conf_map {
            if let Some(tid) = self
                .catalog
                .by_name_lower
                .get(raw_name)
                .map(|i| self.catalog.rows[*i].0)
                .or_else(|| self.catalog.alias_map.get(raw_name).copied())
            {
                if let Some((_, cname, cat, rating)) = self
                    .catalog
                    .by_id
                    .get(&tid)
                    .map(|i| &self.catalog.rows[*i])
                {
                    resolved_conf.insert(cname.to_lowercase(), *conf);
                    if seen_ids.insert(tid) {
                        result.push(PredictedTag {
                            name: cname.clone(),
                            category: cat.clone(),
                            confidence: *conf,
                            rating: norm_rating(rating.as_deref()),
                        });
                    } else if let Some(existing) = result.iter_mut().find(|t| t.name == *cname) {
                        existing.confidence = existing.confidence.max(*conf);
                    }
                }
            }
        }
        // Unknown tags pass through with their predicted category.
        for t in &filtered {
            let key = t.name.trim().to_lowercase();
            let resolved_name = self
                .catalog
                .alias_map
                .get(&key)
                .and_then(|tid| self.catalog.by_id.get(tid))
                .map(|i| self.catalog.rows[*i].1.clone());
            let canon = resolved_name.unwrap_or_else(|| t.name.clone());
            if result.iter().any(|r| r.name == canon) {
                continue;
            }
            result.push(PredictedTag {
                name: canon,
                category: t.category.clone(),
                confidence: t.confidence,
                rating: if t.rating.is_empty() {
                    "none".into()
                } else {
                    t.rating.clone()
                },
            });
        }
        // Implication expansion to a fixpoint over DB-known tags. Mirrors the
        // old `fetch_implications` shape: only rules with target ids and
        // implied ids participate, and target patterns are not consulted.
        if self
            .catalog
            .rules
            .iter()
            .any(|r| !r.target_ids.is_empty() && !r.implied_ids.is_empty())
        {
            for _ in 0..10 {
                let current_ids: HashSet<i32> = seen_ids.clone();
                let mut added = false;
                for rule in &self.catalog.rules {
                    if rule.target_ids.is_empty()
                        || rule.implied_ids.is_empty()
                        || !rule.target_ids.iter().all(|t| current_ids.contains(t))
                    {
                        continue;
                    }
                    for iid in &rule.implied_ids {
                        if seen_ids.insert(*iid) {
                            added = true;
                            if let Some((_, cname, cat, rating)) = self
                                .catalog
                                .by_id
                                .get(iid)
                                .map(|i| &self.catalog.rows[*i])
                            {
                                result.push(PredictedTag {
                                    name: cname.clone(),
                                    category: cat.clone(),
                                    confidence: 1.0,
                                    rating: norm_rating(rating.as_deref()),
                                });
                            }
                        }
                    }
                }
                if !added {
                    break;
                }
            }
        }
        filter_tags_blacklist(result, blacklisted_tags, blacklisted_categories)
    }
}

/// Postprocess predicted tags against the DB: blacklist filter, alias
/// resolution (confidence follows the alias max), implication expansion,
/// category/rating enforcement from DB rows, blacklist re-filter.
pub async fn postprocess_predicted_tags(
    pool: &PgPool,
    tags: Vec<PredictedTag>,
    blacklisted_tags: &[String],
    blacklisted_categories: &[String],
) -> Vec<PredictedTag> {
    let filtered = filter_tags_blacklist(tags, blacklisted_tags, blacklisted_categories);
    if filtered.is_empty() {
        return filtered;
    }
    let cache = TagPostprocessCache::load(pool).await;
    cache.apply(filtered, blacklisted_tags, blacklisted_categories)
}

/// Resolve missing categories for external tag lists from DB tags/aliases.
pub async fn resolve_missing_categories(pool: Option<&PgPool>, items: &mut [RawExternalTag]) {
    let Some(pool) = pool else {
        for it in items.iter_mut() {
            if it.category.is_none() {
                it.category = Some("general".into());
            }
        }
        return;
    };
    let missing: Vec<String> = items
        .iter()
        .filter(|i| i.category.is_none())
        .map(|i| i.name.to_lowercase())
        .collect();
    if missing.is_empty() {
        return;
    }
    let uniq: Vec<String> = {
        let mut seen = HashSet::new();
        missing
            .into_iter()
            .filter(|n| seen.insert(n.clone()))
            .collect()
    };
    let tag_rows: Vec<(String, String)> = sqlx::query_as(
        "SELECT name, category::text FROM blombooru_tags WHERE lower(name) = ANY($1)",
    )
    .bind(&uniq)
    .fetch_all(pool)
    .await
    .unwrap_or_default();
    let mut cat_by_lower: HashMap<String, String> = tag_rows
        .into_iter()
        .map(|(n, c)| (n.to_lowercase(), c))
        .collect();
    let alias_rows: Vec<(String, String, String)> = sqlx::query_as(
        "SELECT a.alias_name, t.name, t.category::text FROM blombooru_tag_aliases a \
         JOIN blombooru_tags t ON t.id = a.target_tag_id WHERE lower(a.alias_name) = ANY($1)",
    )
    .bind(&uniq)
    .fetch_all(pool)
    .await
    .unwrap_or_default();
    for (alias, _target, cat) in alias_rows {
        cat_by_lower.entry(alias.to_lowercase()).or_insert(cat);
    }
    for it in items.iter_mut() {
        if it.category.is_none() {
            it.category = Some(
                cat_by_lower
                    .get(&it.name.to_lowercase())
                    .cloned()
                    .unwrap_or_else(|| "general".into()),
            );
        }
    }
}

// ---------------------------------------------------------------------------
// External tagger (upstream external_client.py + external_parser.py)
// ---------------------------------------------------------------------------

pub const PROVIDER_BLOMBOORU_TAGGER: &str = "blombooru_tagger";
pub const PROVIDER_DANBOORU_AUTOTAGGER: &str = "danbooru_autotagger";
pub const PROVIDER_GENERIC: &str = "generic";

#[derive(Debug, Clone)]
pub enum ExternalError {
    Config(String), // message_key
    Unreachable(String),
    Timeout(String),
    Auth(String),
    Response(String),
    Decode(String),
    Remote {
        status: u16,
        detail: String,
        key: String,
    },
}

impl ExternalError {
    pub fn message_key(&self) -> &str {
        match self {
            ExternalError::Config(d) if d.starts_with("admin.") => d.as_str(),
            ExternalError::Config(_) => "admin.ai_tagger.error_external_invalid_url",
            ExternalError::Unreachable(_) => "admin.ai_tagger.error_external_unreachable",
            ExternalError::Timeout(_) => "admin.ai_tagger.error_external_timeout",
            ExternalError::Auth(_) => "admin.ai_tagger.error_external_auth",
            ExternalError::Response(_) => "admin.ai_tagger.error_external_invalid_response",
            ExternalError::Decode(_) => "admin.ai_tagger.error_decode_failed",
            ExternalError::Remote { key, .. } => key.as_str(),
        }
    }
    pub fn http_status(&self) -> u16 {
        match self {
            ExternalError::Config(_) => 400,
            ExternalError::Decode(_) => 422,
            ExternalError::Unreachable(_) | ExternalError::Auth(_) | ExternalError::Response(_) => {
                502
            }
            ExternalError::Timeout(_) => 504,
            ExternalError::Remote { status, .. } => *status,
        }
    }
    pub fn is_fallbackable(&self) -> bool {
        matches!(
            self,
            ExternalError::Unreachable(_) | ExternalError::Timeout(_)
        )
    }
    pub fn detail(&self) -> String {
        match self {
            ExternalError::Config(d)
            | ExternalError::Unreachable(d)
            | ExternalError::Timeout(d)
            | ExternalError::Auth(d)
            | ExternalError::Response(d)
            | ExternalError::Decode(d) => d.clone(),
            ExternalError::Remote { detail, .. } => detail.clone(),
        }
    }
}

impl std::fmt::Display for ExternalError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}", self.detail())
    }
}
impl std::error::Error for ExternalError {}

pub fn clamp_external_timeout(v: Option<&Value>, default: i64) -> i64 {
    let n = v
        .and_then(Value::as_f64)
        .map(|f| f.round() as i64)
        .unwrap_or(default);
    n.clamp(5, 600)
}

pub fn validate_external_url(raw: &str) -> Result<String, ExternalError> {
    let url = raw.trim();
    if url.is_empty() {
        return Err(ExternalError::Config("External URL is required".into()));
    }
    // Minimal parse: scheme://host[:port][/path]
    let (scheme, rest) = match url.split_once("://") {
        Some(p) => p,
        None => {
            return Err(ExternalError::Config(
                "External URL must use http or https".into(),
            ))
        }
    };
    if !scheme.eq_ignore_ascii_case("http") && !scheme.eq_ignore_ascii_case("https") {
        return Err(ExternalError::Config(
            "External URL must use http or https".into(),
        ));
    }
    let authority = rest.split('/').next().unwrap_or_default();
    let hostport = authority.rsplit('@').next().unwrap_or(authority);
    let host = if hostport.starts_with('[') {
        hostport
            .split(']')
            .next()
            .unwrap_or_default()
            .trim_start_matches('[')
    } else {
        hostport.split(':').next().unwrap_or_default()
    };
    let host_l = host.trim().to_lowercase();
    if host_l.is_empty() {
        return Err(ExternalError::Config(
            "External URL must include a hostname".into(),
        ));
    }
    if ["metadata.google.internal", "metadata.goog", "instance-data"].contains(&host_l.as_str()) {
        return Err(ExternalError::Config("Blocked metadata host".into()));
    }
    if let Ok(ip) = host_l.parse::<std::net::IpAddr>() {
        let blocked = match ip {
            std::net::IpAddr::V4(v4) => {
                v4.is_link_local() || v4.is_unspecified() || v4.is_multicast()
            }
            std::net::IpAddr::V6(v6) => {
                v6.is_unicast_link_local() || v6.is_unspecified() || v6.is_multicast()
            }
        };
        if blocked {
            return Err(ExternalError::Config("Blocked IP address".into()));
        }
    }
    Ok(url.trim_end_matches('/').to_string())
}

fn build_auth_headers(
    api_key: &str,
    auth_header: &str,
    auth_prefix: &str,
) -> Result<Vec<(String, String)>, ExternalError> {
    let token = api_key.trim();
    if token.is_empty() {
        return Ok(vec![]);
    }
    let header_name = if auth_header.trim().is_empty() {
        "Authorization"
    } else {
        auth_header.trim()
    };
    let prefix = auth_prefix.trim();
    if header_name.contains(['\r', '\n'])
        || token.contains(['\r', '\n'])
        || prefix.contains(['\r', '\n'])
    {
        return Err(ExternalError::Config(
            "Invalid authentication header value".into(),
        ));
    }
    let value = if prefix.is_empty() {
        token.to_string()
    } else {
        format!("{prefix} {token}")
    };
    Ok(vec![(header_name.to_string(), value)])
}

pub fn mask_external_settings(ext: &Value) -> Value {
    let mut data = ext.as_object().cloned().unwrap_or_default();
    let has_key = data
        .get("api_key")
        .and_then(Value::as_str)
        .map(|s| !s.trim().is_empty())
        .unwrap_or(false);
    data.insert("api_key".into(), json!(if has_key { "***" } else { "" }));
    data.insert("has_api_key".into(), json!(has_key));
    Value::Object(data)
}

pub fn merge_external_settings(existing: &Value, incoming: &Value) -> Result<Value, ExternalError> {
    let mut merged = existing.as_object().cloned().unwrap_or_default();
    let get = |k: &str| incoming.get(k).filter(|v| !v.is_null());
    if let Some(v) = get("enabled") {
        merged.insert("enabled".into(), json!(v.as_bool().unwrap_or(false)));
    }
    if let Some(v) = get("provider") {
        let p = v.as_str().unwrap_or_default().trim().to_string();
        if ![
            PROVIDER_BLOMBOORU_TAGGER,
            PROVIDER_DANBOORU_AUTOTAGGER,
            PROVIDER_GENERIC,
        ]
        .contains(&p.as_str())
        {
            return Err(ExternalError::Config(
                "admin.ai_tagger.error_external_invalid_provider".into(),
            ));
        }
        merged.insert("provider".into(), json!(p));
    }
    if let Some(v) = get("url") {
        let u = v.as_str().unwrap_or_default().trim().to_string();
        let u = if u.is_empty() {
            u
        } else {
            validate_external_url(&u)?
        };
        merged.insert("url".into(), json!(u));
    }
    if let Some(v) = get("api_key") {
        let k = v.as_str().unwrap_or_default();
        if k != "***" {
            merged.insert("api_key".into(), json!(k.trim()));
        }
    }
    if let Some(v) = get("auth_header") {
        let h = v.as_str().unwrap_or_default().trim();
        merged.insert(
            "auth_header".into(),
            json!(if h.is_empty() { "Authorization" } else { h }),
        );
    }
    if let Some(v) = get("auth_prefix") {
        merged.insert(
            "auth_prefix".into(),
            json!(v.as_str().unwrap_or_default().trim()),
        );
    }
    if let Some(v) = get("request_format") {
        let f = v.as_str().unwrap_or_default().trim();
        if ["multipart", "json_base64"].contains(&f) {
            merged.insert("request_format".into(), json!(f));
        }
    }
    if let Some(v) = get("image_field") {
        let f = v.as_str().unwrap_or_default().trim();
        merged.insert(
            "image_field".into(),
            json!(if f.is_empty() { "file" } else { f }),
        );
    }
    if let Some(v) = get("base64_data_uri") {
        merged.insert(
            "base64_data_uri".into(),
            json!(v.as_bool().unwrap_or(false)),
        );
    }
    if let Some(v) = get("model_name") {
        merged.insert(
            "model_name".into(),
            json!(v.as_str().unwrap_or_default().trim()),
        );
    }
    if let Some(v) = get("timeout_seconds") {
        let dflt = merged
            .get("timeout_seconds")
            .and_then(Value::as_i64)
            .unwrap_or(60);
        merged.insert(
            "timeout_seconds".into(),
            json!(clamp_external_timeout(Some(v), dflt)),
        );
    }
    if let Some(v) = get("fallback_to_local") {
        merged.insert(
            "fallback_to_local".into(),
            json!(v.as_bool().unwrap_or(false)),
        );
    }
    if get("model_settings").is_some() {
        if let Some(ms) = get("model_settings") {
            if ms.is_object() {
                merged.insert("model_settings".into(), ms.clone());
            }
        }
    }
    if !merged
        .get("model_settings")
        .map(|v| v.is_object())
        .unwrap_or(false)
    {
        merged.insert("model_settings".into(), json!({}));
    }
    Ok(Value::Object(merged))
}

fn ext_client() -> Result<reqwest::Client, ExternalError> {
    reqwest::Client::builder()
        .redirect(reqwest::redirect::Policy::none())
        .build()
        .map_err(|e| ExternalError::Response(e.to_string()))
}

fn ext_str<'a>(ext: &'a Value, key: &str, default: &'a str) -> &'a str {
    ext.get(key).and_then(Value::as_str).unwrap_or(default)
}

fn ext_timeout(ext: &Value) -> std::time::Duration {
    let secs = clamp_external_timeout(ext.get("timeout_seconds"), 60);
    std::time::Duration::from_secs(secs.max(1) as u64)
}

struct ExtReply {
    #[allow(dead_code)]
    status: u16,
    body: Vec<u8>,
}

async fn ext_send(req: reqwest::RequestBuilder) -> Result<ExtReply, ExternalError> {
    let resp = req.send().await.map_err(|e| {
        if e.is_timeout() {
            ExternalError::Timeout(e.to_string())
        } else {
            ExternalError::Unreachable(e.to_string())
        }
    })?;
    let status = resp.status().as_u16();
    let body = resp
        .bytes()
        .await
        .map_err(|e| ExternalError::Response(e.to_string()))?
        .to_vec();
    if (300..400).contains(&status) {
        return Err(ExternalError::Response(
            "External server attempted a redirect".into(),
        ));
    }
    if status == 401 || status == 403 {
        return Err(ExternalError::Auth(format!("HTTP {status}")));
    }
    if status >= 400 {
        let text = String::from_utf8_lossy(&body).into_owned();
        let detail = serde_json::from_str::<Value>(&text)
            .ok()
            .and_then(|v| {
                v.get("detail")
                    .or_else(|| v.get("error"))
                    .or_else(|| v.get("message"))
                    .and_then(Value::as_str)
                    .map(|s| s.to_string())
            })
            .unwrap_or_else(|| text.trim().chars().take(200).collect());
        if [400u16, 404, 409].contains(&status) {
            return Err(ExternalError::Remote {
                status,
                detail: if detail.is_empty() {
                    format!("HTTP {status}")
                } else {
                    detail
                },
                key: "admin.ai_tagger.error_external_invalid_response".into(),
            });
        }
        return Err(ExternalError::Response(if detail.is_empty() {
            format!("HTTP {status}")
        } else {
            detail
        }));
    }
    Ok(ExtReply { status, body })
}

fn parse_reply_json(reply: &ExtReply) -> Result<Value, ExternalError> {
    if reply.body.is_empty() {
        return Err(ExternalError::Response(
            "Empty response from external tagger".into(),
        ));
    }
    serde_json::from_slice(&reply.body)
        .map_err(|e| ExternalError::Response(format!("Invalid JSON: {e}")))
}

fn blombooru_base(ext: &Value) -> Result<String, ExternalError> {
    let base = validate_external_url(ext_str(ext, "url", ""))?;
    Ok(base.strip_suffix("/v1").unwrap_or(&base).to_string())
}

fn url_escape(s: &str) -> String {
    let mut out = String::new();
    for b in s.bytes() {
        match b {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' | b'.' | b'~' => {
                out.push(b as char)
            }
            _ => out.push_str(&format!("%{b:02X}")),
        }
    }
    out
}

async fn blombooru_req(
    ext: &Value,
    method: &str,
    path: &str,
    timeout: std::time::Duration,
) -> Result<ExtReply, ExternalError> {
    let base = blombooru_base(ext)?;
    let client = ext_client()?;
    let mut rb = match method {
        "GET" => client.get(format!("{base}{path}")),
        "POST" => client.post(format!("{base}{path}")),
        "DELETE" => client.delete(format!("{base}{path}")),
        _ => client.get(format!("{base}{path}")),
    }
    .timeout(timeout);
    for (k, v) in build_auth_headers(ext_str(ext, "api_key", ""), "Authorization", "Bearer")? {
        rb = rb.header(k, v);
    }
    ext_send(rb).await
}

pub async fn blombooru_health(ext: &Value) -> Result<Value, ExternalError> {
    let to = ext_timeout(ext).min(std::time::Duration::from_secs(15));
    let reply = blombooru_req(ext, "GET", "/v1/health", to).await?;
    let v = parse_reply_json(&reply)?;
    if !v.is_object() {
        return Err(ExternalError::Response(
            "Expected JSON object from /v1/health".into(),
        ));
    }
    Ok(v)
}

pub async fn blombooru_list_models(ext: &Value) -> Result<Vec<Value>, ExternalError> {
    let to = ext_timeout(ext).min(std::time::Duration::from_secs(20));
    let reply = blombooru_req(ext, "GET", "/v1/models", to).await?;
    let v = parse_reply_json(&reply)?;
    if let Some(m) = v.get("models").and_then(Value::as_array) {
        return Ok(m.iter().filter(|x| x.is_object()).cloned().collect());
    }
    if let Some(a) = v.as_array() {
        return Ok(a.iter().filter(|x| x.is_object()).cloned().collect());
    }
    Err(ExternalError::Response(
        "Expected model list from /v1/models".into(),
    ))
}

pub async fn blombooru_model_status(ext: &Value, model: &str) -> Result<Value, ExternalError> {
    let reply = blombooru_req(
        ext,
        "GET",
        &format!("/v1/model-status/{}", url_escape(model)),
        ext_timeout(ext),
    )
    .await?;
    let v = parse_reply_json(&reply)?;
    if !v.is_object() {
        return Err(ExternalError::Response(
            "Expected JSON object from /v1/model-status".into(),
        ));
    }
    Ok(v)
}

pub async fn blombooru_load_model(ext: &Value, model: &str) -> Result<Value, ExternalError> {
    let base = blombooru_base(ext)?;
    let client = ext_client()?;
    let mut rb = client
        .post(format!("{base}/v1/load"))
        .query(&[("model_name", model)])
        .timeout(ext_timeout(ext));
    for (k, v) in build_auth_headers(ext_str(ext, "api_key", ""), "Authorization", "Bearer")? {
        rb = rb.header(k, v);
    }
    let reply = ext_send(rb).await?;
    let v = parse_reply_json(&reply)?;
    if !v.is_object() {
        return Err(ExternalError::Response(
            "Expected JSON object from /v1/load".into(),
        ));
    }
    Ok(v)
}

pub async fn blombooru_delete_model(ext: &Value, model: &str) -> Result<Value, ExternalError> {
    let reply = blombooru_req(
        ext,
        "DELETE",
        &format!("/v1/model/{}", url_escape(model)),
        ext_timeout(ext),
    )
    .await?;
    if reply.body.is_empty() {
        return Ok(json!({"success": true}));
    }
    parse_reply_json(&reply).or_else(|_| Ok(json!({"success": true})))
}

pub async fn blombooru_cancel(ext: &Value, path: &str) -> Result<Value, ExternalError> {
    let reply = blombooru_req(ext, "POST", path, ext_timeout(ext)).await?;
    if reply.body.is_empty() {
        return Ok(json!({"success": true}));
    }
    parse_reply_json(&reply).or_else(|_| Ok(json!({"success": true})))
}

pub async fn blombooru_predict_frames(
    ext: &Value,
    png_frames: &[Vec<u8>],
    model_name: &str,
    general_threshold: f64,
    character_threshold: f64,
    character_tags_first: bool,
    inference_config: Option<&Value>,
) -> Result<Vec<Vec<PredictedTag>>, ExternalError> {
    let base = blombooru_base(ext)?;
    let client = ext_client()?;
    let mut payload = json!({
        "model_name": model_name,
        "general_threshold": general_threshold,
        "character_threshold": character_threshold,
        "hide_rating_tags": false,
        "character_tags_first": character_tags_first,
    });
    if let Some(cfg) = inference_config {
        payload["inference_config"] = cfg.clone();
    }
    let mut form = reqwest::multipart::Form::new().text("payload", payload.to_string());
    for (i, frame) in png_frames.iter().enumerate() {
        let part = reqwest::multipart::Part::bytes(frame.clone())
            .file_name(format!("frame_{i}.png"))
            .mime_str("image/png")
            .map_err(|e| ExternalError::Response(e.to_string()))?;
        form = form.part("frames", part);
    }
    let mut rb = client
        .post(format!("{base}/v1/predict-frames"))
        .multipart(form)
        .timeout(ext_timeout(ext));
    for (k, v) in build_auth_headers(ext_str(ext, "api_key", ""), "Authorization", "Bearer")? {
        rb = rb.header(k, v);
    }
    let reply = ext_send(rb).await?;
    let data = parse_reply_json(&reply)?;
    let frames = data
        .get("frames")
        .and_then(Value::as_array)
        .ok_or_else(|| {
            ExternalError::Response("Expected {'frames': [...]} from /v1/predict-frames".into())
        })?;
    let mut out: Vec<Vec<PredictedTag>> = Vec::new();
    for entry in frames {
        if let Some(tags) = entry.get("tags").and_then(Value::as_array) {
            out.push(tags.iter().filter_map(value_to_predicted_tag).collect());
        } else if let Some(tags) = entry.as_array() {
            out.push(tags.iter().filter_map(value_to_predicted_tag).collect());
        } else {
            return Err(ExternalError::Response(
                "Invalid frame entry in /v1/predict-frames response".into(),
            ));
        }
    }
    if out.len() != png_frames.len() {
        return Err(ExternalError::Response(format!(
            "Expected {} frame results from /v1/predict-frames, got {}",
            png_frames.len(),
            out.len()
        )));
    }
    Ok(out)
}

pub async fn blombooru_upload_custom_model(
    ext: &Value,
    files: &[(String, Vec<u8>, String)],
    name: &str,
) -> Result<Value, ExternalError> {
    let base = blombooru_base(ext)?;
    let client = ext_client()?;
    let mut form = reqwest::multipart::Form::new().text("name", name.to_string());
    for (fname, bytes, ctype) in files {
        let part = reqwest::multipart::Part::bytes(bytes.clone())
            .file_name(fname.clone())
            .mime_str(if ctype.is_empty() {
                "application/octet-stream"
            } else {
                ctype
            })
            .map_err(|e| ExternalError::Response(e.to_string()))?;
        form = form.part("files", part);
    }
    let to = ext_timeout(ext).max(std::time::Duration::from_secs(300));
    let mut rb = client
        .post(format!("{base}/v1/custom-models"))
        .multipart(form)
        .timeout(to);
    for (k, v) in build_auth_headers(ext_str(ext, "api_key", ""), "Authorization", "Bearer")? {
        rb = rb.header(k, v);
    }
    let reply = ext_send(rb).await?;
    let v = parse_reply_json(&reply)?;
    if !v.is_object() {
        return Err(ExternalError::Response(
            "Expected JSON object from /v1/custom-models".into(),
        ));
    }
    Ok(v)
}

/// Streams a remote Blombooru-tagger download and returns the SSE body text
/// (buffered; used by the proxied download endpoint).
pub async fn blombooru_download_buffered(
    ext: &Value,
    model: &str,
) -> Result<String, ExternalError> {
    let base = blombooru_base(ext)?;
    let client = ext_client()?;
    let mut rb = client
        .post(format!("{base}/v1/download/{}", url_escape(model)))
        .timeout(ext_timeout(ext));
    for (k, v) in build_auth_headers(ext_str(ext, "api_key", ""), "Authorization", "Bearer")? {
        rb = rb.header(k, v);
    }
    let mut resp = rb.send().await.map_err(|e| {
        if e.is_timeout() {
            ExternalError::Timeout(e.to_string())
        } else {
            ExternalError::Unreachable(e.to_string())
        }
    })?;
    let status = resp.status().as_u16();
    if status >= 400 {
        let text = resp.text().await.unwrap_or_default();
        if [400u16, 404, 409].contains(&status) {
            return Err(ExternalError::Remote {
                status,
                detail: text.trim().chars().take(200).collect(),
                key: "admin.ai_tagger.error_external_invalid_response".into(),
            });
        }
        return Err(ExternalError::Response(format!("HTTP {status}")));
    }
    let mut out = String::new();
    while let Some(chunk) = resp
        .chunk()
        .await
        .map_err(|e| ExternalError::Response(e.to_string()))?
    {
        out.push_str(&String::from_utf8_lossy(&chunk));
        if !out.ends_with('\n') {
            out.push('\n');
        }
    }
    Ok(out)
}

#[allow(clippy::too_many_arguments)]
pub async fn blombooru_test_model(
    ext: &Value,
    png_bytes: &[u8],
    model_name: &str,
    general_threshold: f64,
    character_threshold: f64,
    hide_rating_tags: bool,
    character_tags_first: bool,
    inference_config: Option<&Value>,
) -> Result<Value, ExternalError> {
    let base = blombooru_base(ext)?;
    let client = ext_client()?;
    let mut payload = json!({
        "model_name": model_name,
        "general_threshold": general_threshold,
        "character_threshold": character_threshold,
        "hide_rating_tags": hide_rating_tags,
        "character_tags_first": character_tags_first,
    });
    if let Some(cfg) = inference_config {
        payload["inference_config"] = cfg.clone();
    }
    let part = reqwest::multipart::Part::bytes(png_bytes.to_vec())
        .file_name("no-thumbnail.png")
        .mime_str("image/png")
        .map_err(|e| ExternalError::Response(e.to_string()))?;
    let form = reqwest::multipart::Form::new()
        .part("file", part)
        .text("payload", payload.to_string());
    let mut rb = client
        .post(format!("{base}/v1/test"))
        .multipart(form)
        .timeout(ext_timeout(ext));
    for (k, v) in build_auth_headers(ext_str(ext, "api_key", ""), "Authorization", "Bearer")? {
        rb = rb.header(k, v);
    }
    let reply = ext_send(rb).await?;
    let v = parse_reply_json(&reply)?;
    if !v.is_object() {
        return Err(ExternalError::Response(
            "Expected JSON object from /v1/test".into(),
        ));
    }
    Ok(v)
}

#[derive(Debug, Clone)]
pub struct RawExternalTag {
    pub name: String,
    pub category: Option<String>,
    pub confidence: Option<f64>,
    pub rating: Option<String>,
}

fn value_to_predicted_tag(v: &Value) -> Option<PredictedTag> {
    let obj = v.as_object()?;
    let name = obj
        .get("name")
        .or_else(|| obj.get("tag"))
        .or_else(|| obj.get("label"))
        .or_else(|| obj.get("text"))
        .and_then(Value::as_str)?;
    let name = normalize_ext_tag_name(name);
    if name.is_empty() {
        return None;
    }
    let cat = obj
        .get("category")
        .or_else(|| obj.get("cat"))
        .or_else(|| obj.get("type"))
        .and_then(|c| normalize_ext_category(Some(c)))
        .or_else(|| {
            if name.to_lowercase().starts_with("rating:") {
                Some("rating".into())
            } else {
                None
            }
        })
        .unwrap_or_else(|| "general".into());
    let conf = ["confidence", "score", "prob", "probability", "weight"]
        .iter()
        .filter_map(|k| obj.get(*k).and_then(Value::as_f64))
        .next()
        .unwrap_or(1.0);
    Some(PredictedTag {
        name,
        category: cat,
        confidence: conf,
        rating: obj
            .get("rating")
            .and_then(Value::as_str)
            .unwrap_or("none")
            .to_string(),
    })
}

pub fn normalize_ext_tag_name(raw: &str) -> String {
    raw.split_whitespace()
        .filter(|s| !s.is_empty())
        .collect::<Vec<_>>()
        .join("_")
}

pub fn normalize_ext_category(raw: Option<&Value>) -> Option<String> {
    let v = raw?;
    if v.is_boolean() || v.is_null() {
        return None;
    }
    let key = match v {
        Value::String(s) => s.trim().to_lowercase(),
        Value::Number(n) => n.to_string(),
        _ => return None,
    };
    match key.as_str() {
        "0" | "general" => Some("general".into()),
        "1" | "artist" | "artists" => Some("artist".into()),
        "3" | "copyright" | "copyrights" | "series" => Some("copyright".into()),
        "4" | "character" | "characters" => Some("character".into()),
        "5" | "meta" => Some("meta".into()),
        "9" | "rating" | "ratings" => Some("rating".into()),
        _ => None,
    }
}

fn parse_ext_f64(v: &Value) -> Option<f64> {
    if v.is_boolean() {
        return None;
    }
    v.as_f64()
        .or_else(|| v.as_str().and_then(|s| s.trim().parse().ok()))
}

fn is_numeric_map(obj: &Map<String, Value>) -> bool {
    !obj.is_empty() && obj.values().all(|v| parse_ext_f64(v).is_some())
}

fn unwrap_envelope(payload: &Value) -> Value {
    let mut current = payload.clone();
    for _ in 0..4 {
        match &current {
            Value::String(s) => {
                let t = s.trim();
                if t.starts_with('{') || t.starts_with('[') {
                    if let Ok(v) = serde_json::from_str::<Value>(t) {
                        current = v;
                        continue;
                    }
                }
                break;
            }
            Value::Array(a) if a.len() == 1 && a[0].is_object() => {
                let item = &a[0];
                let mut unwrapped = false;
                for key in ["tags", "predictions", "results"] {
                    if let Some(inner) = item.get(key) {
                        if matches!(inner, Value::Object(_) | Value::Array(_) | Value::String(_)) {
                            current = inner.clone();
                            unwrapped = true;
                            break;
                        }
                    }
                }
                if unwrapped {
                    continue;
                }
                break;
            }
            Value::Object(obj) => {
                if is_numeric_map(obj) {
                    break;
                }
                let norm_keys: Vec<Option<String>> = obj
                    .keys()
                    .map(|k| normalize_ext_category(Some(&Value::String(k.clone()))))
                    .collect();
                if !norm_keys.is_empty() && norm_keys.iter().all(|n| n.is_some()) {
                    break;
                }
                let mut unwrapped = false;
                for key in ["tags", "results", "predictions", "data", "output"] {
                    if let Some(inner) = obj.get(key) {
                        if matches!(inner, Value::Object(_) | Value::Array(_) | Value::String(_)) {
                            current = inner.clone();
                            unwrapped = true;
                            break;
                        }
                    }
                }
                if unwrapped {
                    continue;
                }
                break;
            }
            _ => break,
        }
    }
    current
}

/// Mirrors upstream parse_external_response.
pub fn parse_external_response(
    payload: &Value,
) -> Result<(Vec<RawExternalTag>, bool, String), String> {
    let unwrapped = unwrap_envelope(payload);
    match &unwrapped {
        Value::String(s) => {
            let names = split_delimited(s);
            let items = names
                .into_iter()
                .map(|n| RawExternalTag {
                    category: if n.to_lowercase().starts_with("rating:") {
                        Some("rating".into())
                    } else {
                        None
                    },
                    name: n,
                    confidence: None,
                    rating: None,
                })
                .collect();
            Ok((items, false, "delimited_string".into()))
        }
        Value::Array(a) => {
            if a.is_empty() {
                return Ok((vec![], false, "tag_list".into()));
            }
            if a.iter().all(|x| x.is_string()) {
                let items = a
                    .iter()
                    .filter_map(|x| {
                        let n = normalize_ext_tag_name(x.as_str().unwrap());
                        if n.is_empty() {
                            None
                        } else {
                            Some(RawExternalTag {
                                category: if n.to_lowercase().starts_with("rating:") {
                                    Some("rating".into())
                                } else {
                                    None
                                },
                                name: n,
                                confidence: None,
                                rating: None,
                            })
                        }
                    })
                    .collect();
                return Ok((items, false, "tag_list".into()));
            }
            if a.iter().any(|x| x.is_object()) {
                let (items, has) = parse_object_list(a);
                return Ok((items, has, "object_list".into()));
            }
            Err("Unsupported list items in external tagger response".into())
        }
        Value::Object(obj) => {
            if obj.is_empty() {
                return Ok((vec![], true, "score_map".into()));
            }
            if is_numeric_map(obj) {
                let mut items = Vec::new();
                for (k, v) in obj {
                    let name = normalize_ext_tag_name(k);
                    if name.is_empty() {
                        continue;
                    }
                    items.push(RawExternalTag {
                        category: if name.to_lowercase().starts_with("rating:") {
                            Some("rating".into())
                        } else {
                            None
                        },
                        name,
                        confidence: parse_ext_f64(v),
                        rating: None,
                    });
                }
                return Ok((items, true, "score_map".into()));
            }
            let mut cat_entries: Vec<(String, Value)> = Vec::new();
            for (k, v) in obj {
                if let Some(nc) = normalize_ext_category(Some(&Value::String(k.clone()))) {
                    if v.is_array() || v.is_object() {
                        cat_entries.push((nc, v.clone()));
                    }
                }
            }
            if !cat_entries.is_empty() {
                let mut items: Vec<RawExternalTag> = Vec::new();
                let mut has_scores = false;
                let mut saw_score_dict = false;
                for (nc, val) in cat_entries {
                    match &val {
                        Value::Object(d) => {
                            saw_score_dict = true;
                            for (rk, rv) in d {
                                let name = normalize_ext_tag_name(rk);
                                let Some(score) = parse_ext_f64(rv) else {
                                    continue;
                                };
                                if name.is_empty() {
                                    continue;
                                }
                                has_scores = true;
                                items.push(RawExternalTag {
                                    name,
                                    category: Some(nc.clone()),
                                    confidence: Some(score),
                                    rating: None,
                                });
                            }
                        }
                        Value::Array(arr) => {
                            for elem in arr {
                                if let Some(s) = elem.as_str() {
                                    let name = normalize_ext_tag_name(s);
                                    if !name.is_empty() {
                                        items.push(RawExternalTag {
                                            name,
                                            category: Some(nc.clone()),
                                            confidence: None,
                                            rating: None,
                                        });
                                    }
                                } else if elem.is_object() {
                                    let (mut parsed, hs) =
                                        parse_object_list(std::slice::from_ref(elem));
                                    if hs {
                                        has_scores = true;
                                    }
                                    for po in parsed.drain(..) {
                                        items.push(RawExternalTag {
                                            category: po.category.or_else(|| Some(nc.clone())),
                                            ..po
                                        });
                                    }
                                }
                            }
                        }
                        _ => {}
                    }
                }
                let fmt = if saw_score_dict || has_scores {
                    "categorized_scores"
                } else {
                    "categorized_lists"
                };
                return Ok((items, has_scores, fmt.into()));
            }
            Err("Unsupported external tagger response format".into())
        }
        _ => Err("Unsupported external tagger response format".into()),
    }
}

fn split_delimited(text: &str) -> Vec<String> {
    let t = text.trim();
    if t.is_empty() {
        return vec![];
    }
    if t.contains([',', ';', '\n', '\r']) {
        t.split([',', ';', '\n', '\r'])
            .map(normalize_ext_tag_name)
            .filter(|p| !p.is_empty())
            .collect()
    } else {
        t.split_whitespace()
            .map(normalize_ext_tag_name)
            .filter(|p| !p.is_empty())
            .collect()
    }
}

fn parse_object_list(items: &[Value]) -> (Vec<RawExternalTag>, bool) {
    let mut out = Vec::new();
    let mut has_scores = false;
    for obj in items {
        let Some(o) = obj.as_object() else { continue };
        let raw_name = ["name", "tag", "label", "text"]
            .iter()
            .find_map(|k| o.get(*k).and_then(Value::as_str));
        let Some(raw_name) = raw_name else { continue };
        let name = normalize_ext_tag_name(raw_name);
        if name.is_empty() {
            continue;
        }
        let mut cat = ["category", "cat", "type"]
            .iter()
            .find_map(|k| o.get(*k).and_then(|v| normalize_ext_category(Some(v))));
        if cat.is_none() && name.to_lowercase().starts_with("rating:") {
            cat = Some("rating".into());
        }
        let mut score: Option<f64> = None;
        for sk in ["confidence", "score", "prob", "probability", "weight"] {
            if let Some(v) = o.get(sk).and_then(parse_ext_f64) {
                score = Some(v);
                has_scores = true;
                break;
            }
        }
        out.push(RawExternalTag {
            name,
            category: cat,
            confidence: score,
            rating: o
                .get("rating")
                .and_then(Value::as_str)
                .map(|s| s.to_string()),
        });
    }
    (out, has_scores)
}

pub fn filter_frame_tags(
    items: &[RawExternalTag],
    has_scores: bool,
    general_threshold: f64,
    character_threshold: f64,
) -> Vec<PredictedTag> {
    let mut best: HashMap<(String, String), PredictedTag> = HashMap::new();
    let mut order: Vec<(String, String)> = Vec::new();
    for item in items {
        if item.name.is_empty() {
            continue;
        }
        let category = item.category.clone().unwrap_or_else(|| "general".into());
        let conf: f64 = if has_scores {
            let Some(c) = item.confidence else { continue };
            if category == "character" && c < character_threshold {
                continue;
            }
            if category == "rating" && c <= 0.5 {
                continue;
            }
            if category != "character" && category != "rating" && c < general_threshold {
                continue;
            }
            c
        } else {
            item.confidence.unwrap_or(1.0)
        };
        let key = (item.name.to_lowercase(), category.clone());
        match best.entry(key.clone()) {
            std::collections::hash_map::Entry::Vacant(e) => {
                order.push(key);
                e.insert(PredictedTag {
                    name: item.name.clone(),
                    category: category.clone(),
                    confidence: conf,
                    rating: item.rating.clone().unwrap_or_else(|| "none".into()),
                });
            }
            std::collections::hash_map::Entry::Occupied(mut e) => {
                if conf > e.get().confidence {
                    e.get_mut().confidence = conf;
                }
            }
        }
    }
    order.into_iter().filter_map(|k| best.remove(&k)).collect()
}

pub fn aggregate_external_frame_tags(
    frame_tag_lists: &[Vec<PredictedTag>],
    general_threshold: f64,
    character_threshold: f64,
    consistency: f64,
    hide_rating_tags: bool,
    character_tags_first: bool,
) -> Vec<PredictedTag> {
    let num_frames = frame_tag_lists.len();
    if num_frames == 0 {
        return vec![];
    }
    let min_hits = if num_frames == 1 {
        1
    } else {
        required_frame_hits(num_frames, consistency)
    };
    // (category, lower_name) -> (name, scores)
    let mut buckets: HashMap<(String, String), (String, Vec<f64>)> = HashMap::new();
    let mut rating_buckets: HashMap<String, (String, Vec<f64>)> = HashMap::new();
    for frame_tags in frame_tag_lists {
        let mut seen: HashSet<(String, String)> = HashSet::new();
        for tag in frame_tags {
            let name = tag.name.trim().to_string();
            if name.is_empty() {
                continue;
            }
            let category = tag.category.trim().to_lowercase();
            let conf = tag.confidence;
            if category == "rating" {
                if hide_rating_tags || conf <= 0.5 {
                    continue;
                }
                let rkey = name.to_lowercase();
                if !seen.insert(("rating".into(), rkey.clone())) {
                    continue;
                }
                rating_buckets
                    .entry(rkey)
                    .or_insert_with(|| (name.clone(), vec![]))
                    .1
                    .push(conf);
                continue;
            }
            let threshold = if category == "character" {
                character_threshold
            } else {
                general_threshold
            };
            if conf < threshold {
                continue;
            }
            let key = (category.clone(), name.to_lowercase());
            if !seen.insert(key.clone()) {
                continue;
            }
            buckets
                .entry(key)
                .or_insert_with(|| (name.clone(), vec![]))
                .1
                .push(conf);
        }
    }
    let mut grouped: HashMap<String, Vec<PredictedTag>> = HashMap::new();
    for ((category, _), (name, scores)) in buckets {
        let hits_needed = if category == "character" { 1 } else { min_hits };
        if scores.len() < hits_needed {
            continue;
        }
        let mean = scores.iter().sum::<f64>() / scores.len() as f64;
        grouped
            .entry(category.clone())
            .or_default()
            .push(PredictedTag::new(&name, &category, mean));
    }
    finish_aggregate_external(
        grouped,
        rating_buckets,
        hide_rating_tags,
        character_tags_first,
    )
}

fn finish_aggregate_external(
    mut grouped: HashMap<String, Vec<PredictedTag>>,
    rating_buckets: HashMap<String, (String, Vec<f64>)>,
    hide_rating_tags: bool,
    character_tags_first: bool,
) -> Vec<PredictedTag> {
    if !hide_rating_tags && !rating_buckets.is_empty() {
        let mut best: Option<(i64, f64, String, f64)> = None;
        for (name, scores) in rating_buckets.values() {
            let sev = rating_severity(name).unwrap_or(-1);
            let peak = scores.iter().copied().fold(f64::NEG_INFINITY, f64::max);
            let mean = scores.iter().sum::<f64>() / scores.len() as f64;
            let cand = (sev, peak, name.clone(), mean);
            if best
                .as_ref()
                .map(|b| (cand.0, cand.1) > (b.0, b.1))
                .unwrap_or(true)
            {
                best = Some(cand);
            }
        }
        if let Some((_, _, name, conf)) = best {
            grouped.insert(
                "rating".into(),
                vec![PredictedTag::new(&name, "rating", conf)],
            );
        }
    }
    let order = [
        "character",
        "copyright",
        "artist",
        "general",
        "meta",
        "rating",
    ];
    if character_tags_first {
        let mut out = Vec::new();
        for cat in order {
            if let Some(mut t) = grouped.remove(cat) {
                t.sort_by(|a, b| {
                    b.confidence
                        .partial_cmp(&a.confidence)
                        .unwrap_or(std::cmp::Ordering::Equal)
                });
                out.extend(t);
            }
        }
        for (_, mut t) in grouped {
            t.sort_by(|a, b| {
                b.confidence
                    .partial_cmp(&a.confidence)
                    .unwrap_or(std::cmp::Ordering::Equal)
            });
            out.extend(t);
        }
        return out;
    }
    let mut out: Vec<PredictedTag> = grouped.into_values().flatten().collect();
    out.sort_by(|a, b| {
        b.confidence
            .partial_cmp(&a.confidence)
            .unwrap_or(std::cmp::Ordering::Equal)
    });
    out
}

pub fn encode_frame_png(img: &image::DynamicImage, max_side: usize) -> Vec<u8> {
    let flat = flatten_to_rgb(img);
    let limit = max_side.max(768);
    let (w, h) = (flat.width(), flat.height());
    let resized = if w.max(h) as usize > limit {
        flat.thumbnail(limit as u32, limit as u32)
    } else {
        flat
    };
    let mut buf = Cursor::new(Vec::new());
    let _ = resized.write_to(&mut buf, image::ImageFormat::Png);
    buf.into_inner()
}

pub fn resolve_external_batch_size(provider: &str, inference_config: Option<&Value>) -> usize {
    if provider != PROVIDER_BLOMBOORU_TAGGER {
        return 1;
    }
    let bs = inference_config
        .and_then(|c| c.get("batch_size"))
        .and_then(Value::as_i64)
        .unwrap_or(8);
    bs.clamp(1, 32) as usize
}

pub fn resolve_external_frame_max_side(inference_config: Option<&Value>) -> usize {
    let input_size = inference_config
        .and_then(|c| c.get("input_size"))
        .and_then(Value::as_i64)
        .unwrap_or(448);
    (input_size.max(0) as usize).max(768)
}

pub fn resolve_external_inference_config(ext: &Value, model_name: &str) -> Option<Value> {
    ext.get("model_settings")
        .and_then(Value::as_object)
        .and_then(|m| m.get(model_name))
        .cloned()
}

async fn generic_predict_frame(ext: &Value, png: &[u8]) -> Result<Value, ExternalError> {
    let provider = ext_str(ext, "provider", PROVIDER_GENERIC);
    let base = validate_external_url(ext_str(ext, "url", ""))?;
    let client = ext_client()?;
    let timeout = ext_timeout(ext);
    if provider == PROVIDER_DANBOORU_AUTOTAGGER {
        let parsed_path = base.split("://").nth(1).unwrap_or_default();
        let endpoint = if !parsed_path.contains('/') || parsed_path.ends_with('/') {
            format!("{}/evaluate", base.trim_end_matches('/'))
        } else {
            base.clone()
        };
        let part = reqwest::multipart::Part::bytes(png.to_vec())
            .file_name("frame.png")
            .mime_str("image/png")
            .map_err(|e| ExternalError::Response(e.to_string()))?;
        let form = reqwest::multipart::Form::new()
            .part("file", part)
            .text("format", "json");
        let mut rb = client.post(endpoint).multipart(form).timeout(timeout);
        for (k, v) in build_auth_headers(ext_str(ext, "api_key", ""), "Authorization", "Bearer")? {
            rb = rb.header(k, v);
        }
        let reply = ext_send(rb).await?;
        return parse_reply_json(&reply);
    }
    // generic
    let field = ext_str(ext, "image_field", "file");
    let field = if field.trim().is_empty() {
        "file"
    } else {
        field.trim()
    };
    let format = ext_str(ext, "request_format", "multipart");
    let mut rb = client.post(base.clone()).timeout(timeout);
    for (k, v) in build_auth_headers(
        ext_str(ext, "api_key", ""),
        ext_str(ext, "auth_header", "Authorization"),
        ext_str(ext, "auth_prefix", "Bearer"),
    )? {
        rb = rb.header(k, v);
    }
    if format == "json_base64" {
        use base64::Engine;
        let mut encoded = base64::engine::general_purpose::STANDARD.encode(png);
        if ext
            .get("base64_data_uri")
            .and_then(Value::as_bool)
            .unwrap_or(false)
        {
            encoded = format!("data:image/png;base64,{encoded}");
        }
        rb = rb.json(&json!({field: encoded}));
    } else {
        let part = reqwest::multipart::Part::bytes(png.to_vec())
            .file_name("frame.png")
            .mime_str("image/png")
            .map_err(|e| ExternalError::Response(e.to_string()))?;
        rb = rb.multipart(reqwest::multipart::Form::new().part(field.to_string(), part));
    }
    let reply = ext_send(rb).await?;
    parse_reply_json(&reply)
}

pub async fn test_external_connection(
    ext: &Value,
    test_png: Option<&[u8]>,
) -> Result<Value, ExternalError> {
    let provider = ext_str(ext, "provider", PROVIDER_BLOMBOORU_TAGGER).to_string();
    let started = Instant::now();
    if provider == PROVIDER_BLOMBOORU_TAGGER {
        let health = blombooru_health(ext).await?;
        let latency_ms = (started.elapsed().as_secs_f64() * 1000.0 * 10.0).round() / 10.0;
        let remote_models = blombooru_list_models(ext).await.unwrap_or_default();
        return Ok(json!({
            "success": true,
            "provider": provider,
            "latency_ms": latency_ms,
            "worker_info": health,
            "remote_models": remote_models,
            "detected_format": "blombooru_v1",
            "message_key": "common.connection_successful",
        }));
    }
    let png_owned: Vec<u8>;
    let png: &[u8] = match test_png {
        Some(p) => p,
        None => {
            let img = image::DynamicImage::ImageRgb8(image::RgbImage::from_pixel(
                64,
                64,
                image::Rgb([255u8, 255, 255]),
            ));
            png_owned = encode_frame_png(&img, 64);
            // leak-free fallback: use thread_local would complicate; encode here
            // by returning through a scoped approach below.
            return test_external_with_png(ext, &png_owned, started).await;
        }
    };
    test_external_with_png(ext, png, started).await
}

async fn test_external_with_png(
    ext: &Value,
    png: &[u8],
    started: Instant,
) -> Result<Value, ExternalError> {
    let provider = ext_str(ext, "provider", PROVIDER_GENERIC).to_string();
    let raw = generic_predict_frame(ext, png).await?;
    let latency_ms = (started.elapsed().as_secs_f64() * 1000.0 * 10.0).round() / 10.0;
    let (items, _has, fmt) = parse_external_response(&raw).map_err(ExternalError::Response)?;
    Ok(json!({
        "success": true,
        "provider": provider,
        "latency_ms": latency_ms,
        "worker_info": Value::Null,
        "remote_models": [],
        "detected_format": fmt,
        "tag_count": items.len(),
        "message_key": "common.connection_successful",
    }))
}

#[allow(dead_code)]
pub async fn probe_external_server(ext: &Value) -> bool {
    let provider = ext_str(ext, "provider", PROVIDER_BLOMBOORU_TAGGER);
    if provider == PROVIDER_BLOMBOORU_TAGGER {
        let mut probe = ext.as_object().cloned().unwrap_or_default();
        probe.insert("timeout_seconds".into(), json!(5));
        let pv = Value::Object(probe);
        return blombooru_health(&pv).await.is_ok();
    }
    let Ok(url) = validate_external_url(ext_str(ext, "url", "")) else {
        return false;
    };
    // host:port extraction
    let authority = url
        .split("://")
        .nth(1)
        .unwrap_or_default()
        .split('/')
        .next()
        .unwrap_or_default();
    let hostport = authority.rsplit('@').next().unwrap_or(authority);
    let (host, port) = if hostport.starts_with('[') {
        let hp = hostport.trim_start_matches('[');
        match hp.split_once(']') {
            Some((h, rest)) => {
                let p = rest
                    .trim_start_matches(':')
                    .parse::<u16>()
                    .ok()
                    .unwrap_or(if url.starts_with("https") { 443 } else { 80 });
                (h.to_string(), p)
            }
            None => (hostport.to_string(), 80),
        }
    } else if let Some((h, p)) = hostport.rsplit_once(':') {
        (
            h.to_string(),
            p.parse::<u16>()
                .unwrap_or(if url.starts_with("https") { 443 } else { 80 }),
        )
    } else {
        (
            hostport.to_string(),
            if url.starts_with("https") { 443 } else { 80 },
        )
    };
    tokio::time::timeout(
        std::time::Duration::from_secs(3),
        tokio::net::TcpStream::connect((host.as_str(), port)),
    )
    .await
    .map(|r| r.is_ok())
    .unwrap_or(false)
}

/// Predict tags for one file through the external provider (frames encoded
/// to PNG, batched per provider rules, aggregated).
#[allow(clippy::too_many_arguments)]
pub async fn predict_external_file(
    ext: &Value,
    file_path: &Path,
    duration: Option<f64>,
    is_video_flag: bool,
    model_name: &str,
    general_threshold: f64,
    character_threshold: f64,
    character_tags_first: bool,
    multi: &MultiFrameSettings,
    pool: Option<&PgPool>,
) -> Result<Vec<PredictedTag>, ExternalError> {
    predict_external_file_checkpointed(
        ext,
        file_path,
        duration,
        is_video_flag,
        model_name,
        general_threshold,
        character_threshold,
        character_tags_first,
        multi,
        pool,
        None,
        &|_, _| {},
        &|_, _| {},
    )
    .await
}

#[allow(clippy::too_many_arguments)]
pub async fn predict_external_file_checkpointed(
    ext: &Value,
    file_path: &Path,
    duration: Option<f64>,
    is_video_flag: bool,
    model_name: &str,
    general_threshold: f64,
    character_threshold: f64,
    character_tags_first: bool,
    multi: &MultiFrameSettings,
    pool: Option<&PgPool>,
    resume: Option<&ExternalFrameCheckpoint>,
    on_progress: &FrameProgressFn,
    on_checkpoint: &ExternalCheckpointFn,
) -> Result<Vec<PredictedTag>, ExternalError> {
    let provider = ext_str(ext, "provider", PROVIDER_BLOMBOORU_TAGGER).to_string();
    let inf_cfg = if provider == PROVIDER_BLOMBOORU_TAGGER {
        resolve_external_inference_config(ext, model_name)
    } else {
        None
    };
    let max_side = resolve_external_frame_max_side(inf_cfg.as_ref());
    let batch_size = resolve_external_batch_size(&provider, inf_cfg.as_ref());
    let (frames, sampled_ts, mut all_frame_tags) = match resume {
        Some(ckpt)
            if ckpt.timestamps.len() > 1 && ckpt.frame_tags.len() <= ckpt.timestamps.len() =>
        {
            let remaining = &ckpt.timestamps[ckpt.frame_tags.len()..];
            let (f, _read) =
                sample_frames_for_timestamps(file_path, remaining, duration, is_video_flag);
            (f, ckpt.timestamps.clone(), ckpt.frame_tags.clone())
        }
        _ => {
            let (f, ts) = sample_frames_with_timestamps(
                file_path,
                multi.effective_max_frames(),
                duration,
                is_video_flag,
            );
            (f, ts, Vec::new())
        }
    };
    if frames.is_empty() && all_frame_tags.is_empty() {
        // Never report an undecodable file as a successful "no tags"
        // prediction: that made bulk jobs count it as unaffected.
        return Err(ExternalError::Decode(
            "Could not decode media for tagging (unsupported or corrupted file)".into(),
        ));
    }
    let total_frames = sampled_ts.len() as i64;
    let pngs: Vec<Vec<u8>> = frames
        .iter()
        .map(|f| encode_frame_png(f, max_side))
        .collect();
    drop(frames);
    if total_frames > 1 {
        on_progress(all_frame_tags.len() as i64, total_frames);
        on_checkpoint(&sampled_ts, &all_frame_tags);
    }
    if provider == PROVIDER_BLOMBOORU_TAGGER {
        for chunk in pngs.chunks(batch_size) {
            let frame_tags = blombooru_predict_frames(
                ext,
                chunk,
                model_name,
                general_threshold,
                character_threshold,
                character_tags_first,
                inf_cfg.as_ref(),
            )
            .await?;
            all_frame_tags.extend(frame_tags);
            if total_frames > 1 {
                on_progress(all_frame_tags.len() as i64, total_frames);
                on_checkpoint(&sampled_ts, &all_frame_tags);
            }
        }
    } else {
        for png in &pngs {
            let raw = generic_predict_frame(ext, png).await?;
            let (mut items, has_scores, _fmt) =
                parse_external_response(&raw).map_err(ExternalError::Response)?;
            resolve_missing_categories(pool, &mut items).await;
            all_frame_tags.push(filter_frame_tags(
                &items,
                has_scores,
                general_threshold,
                character_threshold,
            ));
            if total_frames > 1 {
                on_progress(all_frame_tags.len() as i64, total_frames);
                on_checkpoint(&sampled_ts, &all_frame_tags);
            }
        }
    }
    Ok(aggregate_external_frame_tags(
        &all_frame_tags,
        general_threshold,
        character_threshold,
        multi.consistency(),
        false,
        character_tags_first,
    ))
}

// ---------------------------------------------------------------------------
// Custom model installation (upstream CustomModelManager.install_from_staging)
// ---------------------------------------------------------------------------

pub fn create_staging_dir(ctx: &TaggerCtx) -> Result<PathBuf, String> {
    let root = ctx.custom_models_dir.join(".staging");
    std::fs::create_dir_all(&root).map_err(|e| e.to_string())?;
    let stage = root.join(random_hex(16));
    std::fs::create_dir_all(&stage).map_err(|e| e.to_string())?;
    Ok(stage)
}

pub fn cleanup_staging_dir(dir: &Path) {
    let _ = std::fs::remove_dir_all(dir);
}

pub fn inspect_onnx_and_labels(
    model_path: &Path,
    label_path: &Path,
    config_paths: &[PathBuf],
) -> Result<(Value, ModelInferenceConfig, Vec<String>, Option<String>), String> {
    let mut warnings: Vec<String> = Vec::new();
    let tag_data = parse_label_data(label_path)?;
    let num_labels = tag_data.num_labels();
    let session = build_session(model_path, true)?;
    let meta = inspect_session(&session)?;
    drop(session);

    let matching: Vec<i64> = meta
        .outputs
        .iter()
        .filter(|o| {
            o.get("shape")
                .and_then(Value::as_array)
                .and_then(|s| s.last())
                .and_then(Value::as_i64)
                .map(|n| n as usize == num_labels)
                .unwrap_or(false)
        })
        .filter_map(|o| o.get("index").and_then(Value::as_i64))
        .collect();
    let detected_output_index = if matching.is_empty() {
        if let Some(first) = meta.outputs.first() {
            if let Some(last) = first
                .get("shape")
                .and_then(Value::as_array)
                .and_then(|s| s.last())
                .and_then(Value::as_i64)
            {
                if last > 0 && last as usize != num_labels {
                    warnings.push(format!(
                        "Output tensor '{}' has {last} classes, while label file '{}' defines {num_labels} tags.",
                        first.get("name").and_then(Value::as_str).unwrap_or_default(),
                        label_path.file_name().map(|s| s.to_string_lossy().into_owned()).unwrap_or_default()
                    ));
                }
            }
        }
        0
    } else {
        (*matching.iter().max().unwrap_or(&0)).min(15)
    };

    let mut raw_default = if tag_data.label_format == "camie_json" {
        ModelInferenceConfig {
            input_size: meta.detected_size,
            input_layout: "nhwc".into(),
            color_space: "rgb".into(),
            interpolation: "bilinear".into(),
            normalization: "imagenet".into(),
            norm_mean: IMAGENET_MEAN,
            norm_std: IMAGENET_STD,
            output_activation: "sigmoid".into(),
            output_index: detected_output_index,
            ..ModelInferenceConfig::default()
        }
    } else if meta.is_nchw {
        ModelInferenceConfig {
            input_size: meta.detected_size,
            input_layout: "nchw".into(),
            color_space: "rgb".into(),
            resize_mode: "pad_black".into(),
            interpolation: "bilinear".into(),
            normalization: "minus_one_to_one".into(),
            output_activation: if tag_data.is_pixai {
                "sigmoid".into()
            } else {
                "auto".into()
            },
            output_index: detected_output_index,
            ..ModelInferenceConfig::default()
        }
    } else {
        ModelInferenceConfig {
            input_size: meta.detected_size,
            input_layout: "nhwc".into(),
            color_space: "bgr".into(),
            output_activation: "auto".into(),
            output_index: detected_output_index,
            ..ModelInferenceConfig::default()
        }
    };
    let _ = &mut raw_default;

    let mut config_overrides: Map<String, Value> = Map::new();
    let mut suggested_name: Option<String> = None;
    let mut parsed_extra: Map<String, Value> = Map::new();
    for cfg_path in config_paths {
        let (overrides, sugg, num_classes, hf, arch) = parse_model_config_json(cfg_path)?;
        for (k, v) in overrides {
            config_overrides.insert(k, v);
        }
        if suggested_name.is_none() {
            suggested_name = sugg;
        }
        if let Some(h) = hf {
            parsed_extra.insert("hf_hub_id".into(), json!(h));
        }
        if let Some(a) = arch {
            parsed_extra.insert("architecture".into(), json!(a));
        }
        if let Some(nc) = num_classes {
            if nc as usize != num_labels {
                warnings.push(format!(
                    "Config '{}' declares num_classes={nc}, while label file '{}' defines {num_labels} tags.",
                    cfg_path.file_name().map(|s| s.to_string_lossy().into_owned()).unwrap_or_default(),
                    label_path.file_name().map(|s| s.to_string_lossy().into_owned()).unwrap_or_default()
                ));
            }
        }
    }
    if let Some(ss) = meta.static_spatial_size {
        if let Some(cfg_is) = config_overrides.get("input_size").and_then(Value::as_i64) {
            if cfg_is != ss {
                warnings.push(format!(
                    "ONNX input tensor requires static size {ss}, keeping {ss} instead of config input_size {cfg_is}."
                ));
                config_overrides.insert("input_size".into(), json!(ss));
            }
        }
    }
    let detected = clamp_model_config(Some(&Value::Object(config_overrides)), Some(&raw_default));
    let mut model_info = json!({
        "input_name": meta.input_name,
        "input_shape": shape_to_value(&meta.input_shape),
        "input_dtype": if meta.input_is_f16 { "float16" } else { "float32" },
        "fixed_batch_one": meta.fixed_batch_one,
        "outputs": meta.outputs,
        "num_labels": num_labels,
        "label_format": tag_data.label_format,
    });
    if let Some(obj) = model_info.as_object_mut() {
        for (k, v) in parsed_extra {
            obj.insert(k, v);
        }
    }
    Ok((model_info, detected, warnings, suggested_name))
}

pub fn install_custom_model(
    ctx: &TaggerCtx,
    staging_dir: &Path,
    display_name_raw: &str,
) -> Result<(Value, Vec<String>), String> {
    let mut model_files: Vec<PathBuf> = Vec::new();
    let mut label_files: Vec<PathBuf> = Vec::new();
    let mut config_files: Vec<PathBuf> = Vec::new();
    let mut extra_files: Vec<PathBuf> = Vec::new();
    let mut total_bytes: u64 = 0;
    let rd = std::fs::read_dir(staging_dir).map_err(|e| e.to_string())?;
    let mut entries: Vec<PathBuf> = rd.flatten().map(|e| e.path()).collect();
    entries.sort();
    for item in entries {
        if !item.is_file() {
            return Err("Uploaded bundle contains invalid non-regular files".into());
        }
        let name = item
            .file_name()
            .map(|s| s.to_string_lossy().into_owned())
            .unwrap_or_default();
        let (_, role) = classify_uploaded_filename(&name)?;
        total_bytes += item.metadata().map(|m| m.len()).unwrap_or(0);
        match role.as_str() {
            "model" => model_files.push(item),
            "config" => config_files.push(item),
            "label" => {
                if is_model_config_json(&item) {
                    config_files.push(item);
                } else {
                    label_files.push(item);
                }
            }
            _ => extra_files.push(item),
        }
    }
    if model_files.is_empty() {
        return Err("Exactly one .onnx model file is required (none provided).".into());
    }
    if model_files.len() > 1 {
        return Err(format!(
            "Exactly one .onnx model file is allowed per custom model (got {}).",
            model_files.len()
        ));
    }
    if label_files.is_empty() {
        return Err("A tag label file (.csv, .json, or .txt) is required.".into());
    }
    if label_files.len() > 1 {
        return Err(format!(
            "Exactly one tag label file is allowed per custom model (got {}).",
            label_files.len()
        ));
    }
    let model_file = model_files[0].clone();
    let label_file = label_files[0].clone();
    let (model_info, detected, warnings, suggested) =
        inspect_onnx_and_labels(&model_file, &label_file, &config_files)?;

    let mut clean_name = display_name_raw.trim().to_string();
    if clean_name.is_empty() {
        if let Some(s) = suggested {
            clean_name = s;
        } else {
            let stem = model_file
                .file_stem()
                .map(|s| s.to_string_lossy().into_owned())
                .unwrap_or_default();
            clean_name = if !stem.trim().is_empty() && stem.to_lowercase() != "model" {
                stem
            } else {
                "custom-onnx-model".into()
            };
        }
    }
    if clean_name.chars().count() > 80 {
        clean_name = clean_name
            .chars()
            .take(80)
            .collect::<String>()
            .trim()
            .to_string();
    }

    let mut map = load_custom_models_map(ctx);
    let mut existing: HashSet<String> = map
        .values()
        .filter_map(|e| {
            e.get("slug")
                .and_then(Value::as_str)
                .map(|s| s.to_string())
                .or_else(|| {
                    e.get("id")
                        .and_then(Value::as_str)
                        .and_then(|id| id.strip_prefix(CUSTOM_MODEL_PREFIX).map(|s| s.to_string()))
                })
        })
        .collect();
    if let Ok(rd) = std::fs::read_dir(&ctx.custom_models_dir) {
        for e in rd.flatten() {
            if e.path().is_dir() {
                let n = e.file_name().to_string_lossy().into_owned();
                if !n.starts_with('.') {
                    existing.insert(n);
                }
            }
        }
    }
    let base_slug = slugify(&clean_name);
    let mut slug = base_slug.clone();
    if existing.contains(&slug) {
        let mut idx = 2;
        loop {
            slug = format!("{base_slug}-{idx}");
            if !existing.contains(&slug) {
                break;
            }
            idx += 1;
            if idx > 9999 {
                return Err("Could not generate a unique custom model identifier".into());
            }
        }
    }
    let model_id = format!("{CUSTOM_MODEL_PREFIX}{slug}");
    let dest_dir = ctx.custom_models_dir.join(&slug);
    std::fs::create_dir_all(&ctx.custom_models_dir).map_err(|e| e.to_string())?;
    // Move staged files into the destination directory.
    if dest_dir.exists() {
        return Err(format!("Custom model directory '{slug}' already exists"));
    }
    std::fs::create_dir_all(&dest_dir).map_err(|e| e.to_string())?;
    for item in std::fs::read_dir(staging_dir)
        .map_err(|e| e.to_string())?
        .flatten()
    {
        let p = item.path();
        let fname = p
            .file_name()
            .map(|s| s.to_string_lossy().into_owned())
            .unwrap_or_default();
        std::fs::rename(&p, dest_dir.join(&fname)).map_err(|e| e.to_string())?;
    }

    let cfg_dict = detected.to_value();
    let entry = json!({
        "id": model_id,
        "slug": slug,
        "display_name": clean_name,
        "model_file": model_file.file_name().map(|s| s.to_string_lossy().into_owned()).unwrap_or_default(),
        "label_file": label_file.file_name().map(|s| s.to_string_lossy().into_owned()).unwrap_or_default(),
        "config_files": config_files.iter().map(|p| p.file_name().map(|s| s.to_string_lossy().into_owned()).unwrap_or_default()).collect::<Vec<_>>(),
        "extra_files": extra_files.iter().map(|p| p.file_name().map(|s| s.to_string_lossy().into_owned()).unwrap_or_default()).collect::<Vec<_>>(),
        "size_bytes": total_bytes,
        "model_info": model_info,
        "default_config": cfg_dict.clone(),
        "config": cfg_dict,
        "created_at": utc_now_iso(),
    });
    map.insert(model_id.clone(), entry.clone());
    save_custom_models_map(ctx, &map)?;
    Ok((entry, warnings))
}

// ---------------------------------------------------------------------------
// HuggingFace downloads into the HF cache layout under data/models
// ---------------------------------------------------------------------------

/// Per-file integrity metadata from the HF tree API
/// (`GET /api/models/<repo>/tree/<sha>`): `size` is the file size and
/// `lfs.sha256` the LFS object hash (HF's blob/etag identity Server-side).
#[derive(Debug, Clone, Default, PartialEq)]
pub struct HfFileMeta {
    pub size: Option<u64>,
    pub sha256: Option<String>,
}

pub fn parse_hf_tree_entries(value: &Value) -> HashMap<String, HfFileMeta> {
    let mut out = HashMap::new();
    let Some(arr) = value.as_array() else {
        return out;
    };
    for entry in arr {
        let Some(path) = entry.get("path").and_then(Value::as_str) else {
            continue;
        };
        let lfs = entry.get("lfs");
        let size = lfs
            .and_then(|l| l.get("size"))
            .and_then(Value::as_u64)
            .or_else(|| entry.get("size").and_then(Value::as_u64));
        let sha256 = lfs
            .and_then(|l| l.get("sha256"))
            .and_then(Value::as_str)
            .map(|s| s.trim().to_lowercase())
            .filter(|s| is_sha256_hex(s));
        out.insert(path.to_string(), HfFileMeta { size, sha256 });
    }
    out
}

fn is_sha256_hex(s: &str) -> bool {
    s.len() == 64 && s.chars().all(|c| c.is_ascii_hexdigit())
}

fn sha256_hex(bytes_digest: &[u8]) -> String {
    hex::encode(bytes_digest)
}

pub fn sha256_file(path: &Path) -> Result<String, String> {
    let mut f = std::fs::File::open(path).map_err(|e| e.to_string())?;
    let mut hasher = Sha256::new();
    let mut buf = vec![0u8; 1024 * 1024];
    loop {
        use std::io::Read as _;
        let n = f.read(&mut buf).map_err(|e| e.to_string())?;
        if n == 0 {
            break;
        }
        hasher.update(&buf[..n]);
    }
    Ok(sha256_hex(&hasher.finalize()))
}

/// Sanitizes an HF etag into a safe blob filename. Prefer the expected
/// SHA-256 (HF's canonical LFS blob name), then a usable etag, then random.
fn blob_name_for(expected_sha256: Option<&str>, etag: Option<&str>) -> String {
    if let Some(s) = expected_sha256 {
        let s = s.trim().to_lowercase();
        if is_sha256_hex(&s) {
            return s;
        }
    }
    if let Some(e) = etag {
        let cleaned: String = e
            .trim()
            .trim_matches('"')
            .trim_start_matches(['.', '-', '_'])
            .chars()
            .filter(|c| c.is_ascii_alphanumeric() || *c == '-' || *c == '_' || *c == '.')
            .take(128)
            .collect();
        let cleaned = cleaned.trim_end_matches(['.', '-', '_']).to_string();
        if !cleaned.is_empty() {
            return cleaned;
        }
    }
    random_hex(32)
}

/// Verifies one downloaded file against HF metadata (size + SHA-256) and,
/// when no metadata hash is available, against `expected_sha256` (derived
/// from the HF `x-linked-etag`, which is the LFS SHA-256). A file with no
/// expected hash and no metadata is only size-checked when a size is known.
pub fn check_downloaded_file(
    path: &Path,
    meta: Option<&HfFileMeta>,
    expected_sha256: Option<&str>,
) -> Result<(), String> {
    let md = std::fs::metadata(path).map_err(|e| format!("{}: {e}", path.display()))?;
    if !md.is_file() || md.len() == 0 {
        return Err(format!("{}: missing or empty", path.display()));
    }
    if let Some(expected_size) = meta.and_then(|m| m.size) {
        if md.len() != expected_size {
            return Err(format!(
                "{}: size {} != expected {expected_size}",
                path.display(),
                md.len()
            ));
        }
    }
    let want = meta
        .and_then(|m| m.sha256.as_deref())
        .or_else(|| expected_sha256.filter(|s| is_sha256_hex(s)));
    if let Some(want) = want {
        let got = sha256_file(path)?;
        if got != want.to_lowercase() {
            return Err(format!(
                "{}: sha256 mismatch (got {got}, expected {})",
                path.display(),
                want.to_lowercase()
            ));
        }
    }
    Ok(())
}

async fn fetch_hf_file_metadata(
    repo: &str,
    sha: &str,
) -> Result<HashMap<String, HfFileMeta>, String> {
    let url = format!("https://huggingface.co/api/models/{repo}/tree/{sha}");
    let v: Value = reqwest::get(&url)
        .await
        .map_err(|e| format!("failed to reach HuggingFace: {e}"))?
        .error_for_status()
        .map_err(|e| format!("HuggingFace API error: {e}"))?
        .json()
        .await
        .map_err(|e| format!("invalid HuggingFace API response: {e}"))?;
    Ok(parse_hf_tree_entries(&v))
}

/// Removes orphaned partial-download temp files (upstream
/// `cleanup_orphaned_model_temp_files`): `tmp*` in the models root and the
/// repo's blobs directory.
fn cleanup_orphan_model_temps(models_dir: &Path, blobs_dir: &Path) {
    for dir in [models_dir, blobs_dir] {
        let Ok(rd) = std::fs::read_dir(dir) else {
            continue;
        };
        for entry in rd.flatten() {
            let name = entry.file_name().to_string_lossy().into_owned();
            if name.starts_with("tmp") && entry.path().is_file() {
                let _ = std::fs::remove_file(entry.path());
            }
        }
    }
}

#[allow(clippy::too_many_arguments)]
async fn hf_download_file(
    url: &str,
    blob_dir: &Path,
    task: &DownloadTask,
    cumulative_before: u64,
    started: std::time::Instant,
    fname: &str,
    file_index: usize,
    expected_total: u64,
    expected_meta: Option<&HfFileMeta>,
) -> Result<(String, u64), String> {
    let client = reqwest::Client::builder()
        .redirect(reqwest::redirect::Policy::limited(10))
        .build()
        .map_err(|e| e.to_string())?;
    let mut resp = client
        .get(url)
        .send()
        .await
        .map_err(|e| format!("download failed for {url}: {e}"))?;
    if !resp.status().is_success() {
        return Err(format!("download failed for {url}: HTTP {}", resp.status()));
    }
    let etag_header = resp
        .headers()
        .get("x-linked-etag")
        .and_then(|v| v.to_str().ok())
        .map(|s| s.trim_matches('"').to_string());
    // `x-linked-size` is sent by HF on resolve redirects when available.
    let linked_size = resp
        .headers()
        .get("x-linked-size")
        .and_then(|v| v.to_str().ok())
        .and_then(|s| s.trim().parse::<u64>().ok());
    let total = resp.content_length().unwrap_or(0);
    let expected_size = expected_meta
        .and_then(|m| m.size)
        .or(linked_size)
        .filter(|n| *n > 0);
    std::fs::create_dir_all(blob_dir).map_err(|e| e.to_string())?;
    let tmp = blob_dir.join(format!("tmp.{}", random_hex(6)));
    let mut file = std::fs::File::create(&tmp).map_err(|e| e.to_string())?;
    let mut hasher = Sha256::new();
    let mut downloaded: u64 = 0;
    let mut last_report = std::time::Instant::now();
    let stream_result = async {
        while let Some(chunk) = resp.chunk().await.map_err(|e| e.to_string())? {
            if task.is_cancelled() {
                return Err("cancelled".into());
            }
            hasher.update(&chunk);
            file.write_all(&chunk).map_err(|e| e.to_string())?;
            downloaded += chunk.len() as u64;
            let now = std::time::Instant::now();
            if now.duration_since(last_report) >= std::time::Duration::from_millis(250)
                || (total > 0 && downloaded >= total)
            {
                last_report = now;
                let total_dl = cumulative_before + downloaded;
                let elapsed = started.elapsed().as_secs_f64().max(0.001);
                let effective_total = expected_total.max(total_dl);
                let percent = if effective_total > 0 {
                    Some(((total_dl as f64 / effective_total as f64) * 100.0).min(99.9))
                } else {
                    None
                };
                task.notify(json!({
                "type": "progress",
                "filename": fname,
                "file_index": file_index,
                "file_downloaded_bytes": downloaded,
                "file_total_bytes": if total > 0 { json!(total) } else { Value::Null },
                "downloaded_bytes": total_dl,
                "total_bytes": if effective_total > 0 { json!(effective_total) } else { Value::Null },
                "percent": percent,
                "speed_bps": (total_dl as f64 / elapsed) as u64,
                "elapsed_seconds": (elapsed * 10.0).round() / 10.0,
            }));
            }
        }
        Ok(())
    };
    if let Err(e) = stream_result.await {
        drop(file);
        let _ = std::fs::remove_file(&tmp);
        return Err(e);
    }
    if let Err(e) = file.sync_all() {
        drop(file);
        let _ = std::fs::remove_file(&tmp);
        return Err(e.to_string());
    }
    drop(file);
    // Integrity: Content-Length, HF metadata size, and SHA-256 (metadata
    // hash wins; the x-linked-etag is the LFS SHA-256 when metadata is
    // unavailable). Any mismatch discards the temp file — a partial or
    // corrupt blob is never renamed into the cache.
    if total > 0 && downloaded != total {
        let _ = std::fs::remove_file(&tmp);
        return Err(format!(
            "download incomplete for {fname}: got {downloaded} of {total} bytes"
        ));
    }
    if let Some(want_size) = expected_size {
        if downloaded != want_size {
            let _ = std::fs::remove_file(&tmp);
            return Err(format!(
                "download size mismatch for {fname}: got {downloaded}, expected {want_size}"
            ));
        }
    }
    let computed_sha = sha256_hex(&hasher.finalize());
    let expected_sha = expected_meta
        .and_then(|m| m.sha256.as_deref())
        .filter(|s| is_sha256_hex(s))
        .or_else(|| etag_header.as_deref().filter(|s| is_sha256_hex(s)));
    if let Some(want) = expected_sha {
        if computed_sha != want.to_lowercase() {
            let _ = std::fs::remove_file(&tmp);
            return Err(format!(
                "download integrity check failed for {fname}: sha256 {computed_sha} != expected {}",
                want.to_lowercase()
            ));
        }
    }
    let blob_name = blob_name_for(expected_sha, etag_header.as_deref());
    let blob_path = blob_dir.join(&blob_name);
    if blob_path.exists() {
        // Same content already cached (verified by hash above when a hash
        // was expected); discard the duplicate temp file.
        let _ = std::fs::remove_file(&tmp);
    } else {
        std::fs::rename(&tmp, &blob_path).map_err(|e| {
            let _ = std::fs::remove_file(&tmp);
            e.to_string()
        })?;
    }
    Ok((blob_name, downloaded))
}

/// Downloads (or verifies) a built-in model into the HF cache layout and
/// loads it. Reports progress through `task`. Blocking file writes are
/// small; chunks arrive on the async runtime.
pub async fn download_model_http(
    svc: Arc<TaggerService>,
    ctx: TaggerCtx,
    wd: Value,
    model: &str,
    task: Arc<DownloadTask>,
) -> Result<(), String> {
    let repo = builtin_repo(model)
        .ok_or_else(|| format!("Unknown model: {model}"))?
        .to_string();
    let (req_files, _mf, _lf) = repo_files(&repo);
    let models_dir = ctx.models_dir.clone();
    let repo_dir = hf_repo_dir(&models_dir, &repo);
    let snapshots = repo_dir.join("snapshots");
    let blobs = repo_dir.join("blobs");
    std::fs::create_dir_all(&snapshots).map_err(|e| e.to_string())?;
    std::fs::create_dir_all(&blobs).map_err(|e| e.to_string())?;
    cleanup_orphan_model_temps(&models_dir, &blobs);

    // Resolve commit sha.
    let missing: Vec<String> = req_files
        .iter()
        .filter(|f| find_repo_file(&models_dir, &repo, f).is_none())
        .map(|f| f.to_string())
        .collect();
    let sha = if missing.is_empty() {
        // Still need refs/main for correctness; resolve cheaply.
        resolve_hf_sha(&repo)
            .await
            .unwrap_or_else(|_| "main".to_string())
    } else {
        resolve_hf_sha(&repo).await?
    };
    let snap_dir = snapshots.join(&sha);
    std::fs::create_dir_all(&snap_dir).map_err(|e| e.to_string())?;
    let refs_dir = repo_dir.join("refs");
    std::fs::create_dir_all(&refs_dir).map_err(|e| e.to_string())?;
    let _ = std::fs::write(refs_dir.join("main"), &sha);

    // Integrity metadata (size + LFS SHA-256 per file) from the HF tree
    // API. Best-effort: when unavailable we still verify Content-Length,
    // x-linked-size, and the etag-derived SHA-256 during download.
    let file_meta: HashMap<String, HfFileMeta> = if sha == "main" {
        HashMap::new()
    } else {
        match fetch_hf_file_metadata(&repo, &sha).await {
            Ok(m) => m,
            Err(e) => {
                tracing::warn!("AI tagger: HF integrity metadata unavailable for {repo}: {e}");
                HashMap::new()
            }
        }
    };

    let expected_total = download_size_bytes(model, &repo);
    let started = std::time::Instant::now();
    let mut cumulative: u64 = 0;
    for (idx, fname) in req_files.iter().enumerate() {
        if task.is_cancelled() {
            task.notify(json!({"type": "cancelled"}));
            return Err("cancelled".into());
        }
        let dest_link = snap_dir.join(fname);
        let meta = file_meta.get(*fname);
        // Re-download unless the existing snapshot file verifies against
        // HF metadata (size/SHA-256). A stale or corrupt file is replaced
        // rather than trusted because it merely exists.
        let existing_ok = std::fs::symlink_metadata(&dest_link).is_ok()
            && check_downloaded_file(&dest_link, meta, None).is_ok();
        if existing_ok {
            continue;
        }
        if std::fs::symlink_metadata(&dest_link).is_ok() {
            let _ = std::fs::remove_file(&dest_link);
        }
        let url = format!("https://huggingface.co/{repo}/resolve/{sha}/{fname}");
        let (blob_name, downloaded) = hf_download_file(
            &url,
            &blobs,
            &task,
            cumulative,
            started,
            fname,
            idx + 1,
            expected_total,
            meta,
        )
        .await?;
        cumulative += downloaded;
        let blob_path = blobs.join(&blob_name);
        link_or_copy(&blob_path, &dest_link)?;
    }

    // Final verification of every required file before reporting success.
    for fname in &req_files {
        let dest_link = snap_dir.join(fname);
        let meta = file_meta.get(*fname);
        if let Err(e) = check_downloaded_file(&dest_link, meta, None) {
            task.notify(json!({"type": "error", "error": e.clone()}));
            return Err(e);
        }
    }

    // Load the model (also validates the download).
    let svc2 = svc.clone();
    let ctx2 = ctx.clone();
    let wd2 = wd.clone();
    let model_owned = model.to_string();
    let load_res =
        tokio::task::spawn_blocking(move || svc2.ensure_loaded_blocking(&ctx2, &wd2, &model_owned))
            .await;
    match load_res {
        Ok(Ok(())) => {
            let batch = svc.optimal_batch_size_for(model);
            task.notify(json!({
                "type": "complete",
                "model": model,
                "optimal_batch_size": batch,
                "message": format!("Model {model} downloaded and loaded successfully"),
            }));
            Ok(())
        }
        Ok(Err(e)) => {
            task.notify(json!({"type": "error", "error": e}));
            Err(e)
        }
        Err(e) => {
            task.notify(json!({"type": "error", "error": e.to_string()}));
            Err(e.to_string())
        }
    }
}

async fn resolve_hf_sha(repo: &str) -> Result<String, String> {
    let url = format!("https://huggingface.co/api/models/{repo}");
    let v: Value = reqwest::get(&url)
        .await
        .map_err(|e| format!("failed to reach HuggingFace: {e}"))?
        .error_for_status()
        .map_err(|e| format!("HuggingFace API error: {e}"))?
        .json()
        .await
        .map_err(|e| format!("invalid HuggingFace API response: {e}"))?;
    v.get("sha")
        .and_then(Value::as_str)
        .map(|s| s.to_string())
        .ok_or_else(|| "HuggingFace API response missing sha".to_string())
}

fn link_or_copy(src: &Path, dst: &Path) -> Result<(), String> {
    if let Some(parent) = dst.parent() {
        std::fs::create_dir_all(parent).map_err(|e| e.to_string())?;
    }
    // Clear a stale/dangling destination link so symlink creation cannot fail.
    if std::fs::symlink_metadata(dst).is_ok() {
        let _ = std::fs::remove_file(dst);
    }
    #[cfg(unix)]
    {
        if std::os::unix::fs::symlink(src, dst).is_ok() {
            return Ok(());
        }
    }
    std::fs::copy(src, dst).map_err(|e| e.to_string())?;
    Ok(())
}

pub fn delete_builtin_model(ctx: &TaggerCtx, model: &str) -> Result<bool, String> {
    let primary = builtin_repo(model).ok_or_else(|| format!("Unknown model: {model}"))?;
    let mut deleted = false;
    let mut repos = vec![primary.to_string()];
    if let Some((_, legacy)) = LEGACY_MODEL_VARIANTS.iter().find(|(n, _)| *n == model) {
        repos.extend(legacy.iter().map(|s| s.to_string()));
    }
    for repo in repos {
        let dir = hf_repo_dir(&ctx.models_dir, &repo);
        if dir.exists() {
            std::fs::remove_dir_all(&dir).map_err(|e| e.to_string())?;
            deleted = true;
        }
    }
    Ok(deleted)
}

// ---------------------------------------------------------------------------
// Frame checkpoints (upstream job_manager `_save_frame_checkpoint` etc.)
// Local scores are stored as `<mid>.npz` (zip of timestamps.npy/scores.npy,
// readable by numpy and by this module), external frame tags as
// `<mid>.json` (`{"timestamps": [...], "frame_tags": [[...], ...]}`), under
// `data/ai_tagger_jobs/<job_id>/checkpoints/`.
// ---------------------------------------------------------------------------

pub type LocalFrameCheckpointData = (Vec<f64>, Vec<Vec<f32>>);
pub type ExternalFrameCheckpointData = (Vec<f64>, Vec<Vec<PredictedTag>>);
pub type FrameProgressFn = dyn Fn(i64, i64) + Send + Sync;
pub type LocalCheckpointFn = dyn Fn(&[f64], &[Vec<f32>]) + Send + Sync;
pub type ExternalCheckpointFn = dyn Fn(&[f64], &[Vec<PredictedTag>]) + Send + Sync;

#[derive(Debug, Clone)]
pub struct ExternalFrameCheckpoint {
    pub timestamps: Vec<f64>,
    pub frame_tags: Vec<Vec<PredictedTag>>,
}

#[derive(Debug, Clone)]
pub enum FrameCheckpoint {
    Local {
        timestamps: Vec<f64>,
        scores: Vec<Vec<f32>>,
    },
    External(ExternalFrameCheckpoint),
}

pub fn job_checkpoints_dir(jobs_dir: &Path, job_id: &str) -> PathBuf {
    jobs_dir.join(job_id).join("checkpoints")
}

fn npy_encode(descr: &str, shape: &[usize], data: &[u8]) -> Vec<u8> {
    let shape_str = if shape.len() == 1 {
        format!("({},)", shape[0])
    } else {
        let parts: Vec<String> = shape.iter().map(|d| d.to_string()).collect();
        format!("({})", parts.join(", "))
    };
    let dict = format!("{{'descr': '{descr}', 'fortran_order': False, 'shape': {shape_str}, }}");
    // Header (including the 10-byte v1 preamble) padded to a 64-byte boundary.
    let total_without_pad = 10 + dict.len() + 1;
    let pad = (64 - (total_without_pad % 64)) % 64;
    let header = format!("{dict}{}\n", " ".repeat(pad));
    let mut out = Vec::with_capacity(10 + header.len() + data.len());
    out.extend_from_slice(b"\x93NUMPY");
    out.push(1);
    out.push(0);
    out.extend_from_slice(&(header.len() as u16).to_le_bytes());
    out.extend_from_slice(header.as_bytes());
    out.extend_from_slice(data);
    out
}

fn npy_decode(data: &[u8]) -> Result<(String, Vec<usize>, &[u8]), String> {
    if data.len() < 10 || &data[0..6] != b"\x93NUMPY" {
        return Err("invalid npy magic".into());
    }
    let major = data[6];
    let (header_len, offset) = if major == 1 {
        (u16::from_le_bytes([data[8], data[9]]) as usize, 10usize)
    } else if major == 2 || major == 3 {
        if data.len() < 12 {
            return Err("truncated npy header".into());
        }
        (
            u32::from_le_bytes([data[8], data[9], data[10], data[11]]) as usize,
            12usize,
        )
    } else {
        return Err(format!("unsupported npy version {major}"));
    };
    let end = offset + header_len;
    if data.len() < end {
        return Err("truncated npy header".into());
    }
    let header = String::from_utf8_lossy(&data[offset..end]).into_owned();
    let descr = header
        .split("'descr':")
        .nth(1)
        .and_then(|s| s.trim().trim_start_matches('\'').split('\'').next())
        .unwrap_or_default()
        .trim()
        .to_string();
    if header.contains("'fortran_order': True") {
        return Err("fortran-order npy not supported".into());
    }
    let shape_part = header
        .split("'shape':")
        .nth(1)
        .and_then(|s| s.split(')').next())
        .unwrap_or("");
    let shape: Vec<usize> = shape_part
        .trim()
        .trim_start_matches('(')
        .split(',')
        .filter_map(|p| p.trim().parse::<usize>().ok())
        .collect();
    Ok((descr, shape, &data[end..]))
}

fn scores_to_npz_bytes(timestamps: &[f64], scores: &[Vec<f32>]) -> Result<Vec<u8>, String> {
    let mut ts_bytes = Vec::with_capacity(timestamps.len() * 8);
    for t in timestamps {
        ts_bytes.extend_from_slice(&t.to_le_bytes());
    }
    let cols = scores.first().map(|r| r.len()).unwrap_or(0);
    let mut score_bytes = Vec::with_capacity(scores.len() * cols * 4);
    for row in scores {
        if row.len() != cols {
            return Err("ragged scores matrix".into());
        }
        for v in row {
            score_bytes.extend_from_slice(&v.to_le_bytes());
        }
    }
    let shape: &[usize] = if scores.is_empty() {
        &[0, 0]
    } else {
        &[scores.len(), cols]
    };
    let buf = Cursor::new(Vec::new());
    let mut zw = zip::ZipWriter::new(buf);
    let opts = zip::write::SimpleFileOptions::default()
        .compression_method(zip::CompressionMethod::Deflated);
    use std::io::Write as _;
    zw.start_file("timestamps.npy", opts)
        .map_err(|e| e.to_string())?;
    zw.write_all(&npy_encode("<f8", &[timestamps.len()], &ts_bytes))
        .map_err(|e| e.to_string())?;
    zw.start_file("scores.npy", opts)
        .map_err(|e| e.to_string())?;
    zw.write_all(&npy_encode("<f4", shape, &score_bytes))
        .map_err(|e| e.to_string())?;
    let buf = zw.finish().map_err(|e| e.to_string())?;
    Ok(buf.into_inner())
}

fn npz_to_scores(bytes: &[u8]) -> Result<(Vec<f64>, Vec<Vec<f32>>), String> {
    let mut archive = zip::ZipArchive::new(Cursor::new(bytes)).map_err(|e| e.to_string())?;
    let mut read_entry = |name: &str| -> Result<Vec<u8>, String> {
        let mut entry = archive.by_name(name).map_err(|e| e.to_string())?;
        let mut out = Vec::new();
        entry.read_to_end(&mut out).map_err(|e| e.to_string())?;
        Ok(out)
    };
    let ts_raw = read_entry("timestamps.npy")?;
    let (tdescr, tshape, tdata) = npy_decode(&ts_raw)?;
    if tdescr != "<f8" {
        return Err(format!("unsupported timestamps dtype {tdescr}"));
    }
    let n_ts = tshape.first().copied().unwrap_or(0);
    if tdata.len() < n_ts * 8 {
        return Err("truncated timestamps".into());
    }
    let timestamps: Vec<f64> = (0..n_ts)
        .map(|i| f64::from_le_bytes(tdata[i * 8..i * 8 + 8].try_into().unwrap()))
        .collect();
    let sc_raw = read_entry("scores.npy")?;
    let (sdescr, sshape, sdata) = npy_decode(&sc_raw)?;
    if sdescr != "<f4" {
        return Err(format!("unsupported scores dtype {sdescr}"));
    }
    let (rows, cols) = if sshape.len() == 2 {
        (sshape[0], sshape[1])
    } else if sshape.len() == 1 {
        (1, sshape[0])
    } else {
        (0, 0)
    };
    if rows > 0 && sdata.len() < rows * cols * 4 {
        return Err("truncated scores".into());
    }
    let mut scores = Vec::with_capacity(rows);
    for r in 0..rows {
        let mut row = Vec::with_capacity(cols);
        for c in 0..cols {
            let off = (r * cols + c) * 4;
            row.push(f32::from_le_bytes(sdata[off..off + 4].try_into().unwrap()));
        }
        scores.push(row);
    }
    Ok((timestamps, scores))
}

fn atomic_write_bytes(path: &Path, bytes: &[u8]) -> Result<(), String> {
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent).map_err(|e| e.to_string())?;
    }
    let tmp = path.with_extension(format!("tmp.{}.{}", std::process::id(), random_hex(4)));
    std::fs::write(&tmp, bytes).map_err(|e| e.to_string())?;
    std::fs::rename(&tmp, path).map_err(|e| {
        let _ = std::fs::remove_file(&tmp);
        e.to_string()
    })
}

pub fn save_local_frame_checkpoint(
    checkpoints_dir: &Path,
    media_id: i32,
    timestamps: &[f64],
    scores: &[Vec<f32>],
) {
    if timestamps.is_empty() {
        return;
    }
    let Ok(bytes) = scores_to_npz_bytes(timestamps, scores) else {
        return;
    };
    let _ = atomic_write_bytes(&checkpoints_dir.join(format!("{media_id}.npz")), &bytes);
}

pub fn load_local_frame_checkpoint(
    checkpoints_dir: &Path,
    media_id: i32,
) -> Option<(Vec<f64>, Vec<Vec<f32>>)> {
    let bytes = std::fs::read(checkpoints_dir.join(format!("{media_id}.npz"))).ok()?;
    let (timestamps, scores) = npz_to_scores(&bytes).ok()?;
    if scores.len() > timestamps.len() {
        return None;
    }
    Some((timestamps, scores))
}

pub fn save_external_frame_checkpoint(
    checkpoints_dir: &Path,
    media_id: i32,
    timestamps: &[f64],
    frame_tags: &[Vec<PredictedTag>],
) {
    if timestamps.is_empty() {
        return;
    }
    let value = json!({
        "timestamps": timestamps,
        "frame_tags": frame_tags
            .iter()
            .map(|ft| ft.iter().map(|t| t.to_value()).collect::<Vec<_>>())
            .collect::<Vec<_>>(),
    });
    let _ = atomic_write_json(&checkpoints_dir.join(format!("{media_id}.json")), &value);
}

pub fn load_external_frame_checkpoint(
    checkpoints_dir: &Path,
    media_id: i32,
) -> Option<ExternalFrameCheckpoint> {
    let text = std::fs::read_to_string(checkpoints_dir.join(format!("{media_id}.json"))).ok()?;
    let data: Value = serde_json::from_str(&text).ok()?;
    let obj = data.as_object()?;
    let timestamps: Vec<f64> = obj
        .get("timestamps")?
        .as_array()?
        .iter()
        .filter_map(Value::as_f64)
        .collect();
    let frame_tags: Vec<Vec<PredictedTag>> = obj
        .get("frame_tags")?
        .as_array()?
        .iter()
        .map(|entry| {
            entry
                .as_array()
                .map(|arr| {
                    arr.iter()
                        .filter_map(|t| {
                            let o = t.as_object()?;
                            Some(PredictedTag {
                                name: o.get("name")?.as_str()?.to_string(),
                                category: o
                                    .get("category")
                                    .and_then(Value::as_str)
                                    .unwrap_or("general")
                                    .to_string(),
                                confidence: o
                                    .get("confidence")
                                    .and_then(Value::as_f64)
                                    .unwrap_or(1.0),
                                rating: o
                                    .get("rating")
                                    .and_then(Value::as_str)
                                    .unwrap_or("none")
                                    .to_string(),
                            })
                        })
                        .collect()
                })
                .unwrap_or_default()
        })
        .collect();
    Some(ExternalFrameCheckpoint {
        timestamps,
        frame_tags,
    })
}

pub fn delete_frame_checkpoint(checkpoints_dir: &Path, media_id: i32) {
    for ext in ["npz", "json"] {
        let _ = std::fs::remove_file(checkpoints_dir.join(format!("{media_id}.{ext}")));
    }
}

pub fn load_frame_checkpoint_for_mode(
    checkpoints_dir: &Path,
    media_id: i32,
    external: bool,
) -> Option<FrameCheckpoint> {
    if external {
        load_external_frame_checkpoint(checkpoints_dir, media_id).map(FrameCheckpoint::External)
    } else {
        load_local_frame_checkpoint(checkpoints_dir, media_id)
            .map(|(timestamps, scores)| FrameCheckpoint::Local { timestamps, scores })
    }
}

// ---------------------------------------------------------------------------
// Background jobs (data/ai_tagger_jobs/<id>/{meta.json,media_ids.json,results.jsonl})
// ---------------------------------------------------------------------------

pub fn valid_job_id(id: &str) -> bool {
    id.len() >= 12
        && id.len() <= 64
        && id
            .chars()
            .all(|c| c.is_ascii_hexdigit() && !c.is_ascii_uppercase())
}

fn atomic_write_json(path: &Path, data: &Value) -> Result<(), String> {
    let tmp = path.with_extension(format!("tmp.{}.{}", std::process::id(), random_hex(4)));
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent).map_err(|e| e.to_string())?;
    }
    std::fs::write(
        &tmp,
        serde_json::to_string(data).map_err(|e| e.to_string())?,
    )
    .map_err(|e| e.to_string())?;
    std::fs::rename(&tmp, path).map_err(|e| {
        let _ = std::fs::remove_file(&tmp);
        e.to_string()
    })
}

pub fn read_job_meta(jobs_dir: &Path, job_id: &str) -> Option<Value> {
    if !valid_job_id(job_id) {
        return None;
    }
    let text = std::fs::read_to_string(jobs_dir.join(job_id).join("meta.json")).ok()?;
    serde_json::from_str(&text).ok()
}

fn jobs_initialized_dirs() -> &'static Mutex<HashSet<PathBuf>> {
    static S: OnceLock<Mutex<HashSet<PathBuf>>> = OnceLock::new();
    S.get_or_init(|| Mutex::new(HashSet::new()))
}

/// Upstream `initialize_on_startup`: persisted jobs that were queued/running
/// when the previous process died become `interrupted` (resumable), with
/// current-frame progress cleared. Runs at most once per jobs dir per
/// process, triggered lazily by the first job listing/creation/resume —
/// before any job of this process exists, so in-process jobs are never
/// mis-marked.
pub fn initialize_jobs_on_startup(jobs_dir: &Path) {
    let Ok(rd) = std::fs::read_dir(jobs_dir) else {
        return;
    };
    let now = utc_now_iso();
    for entry in rd.flatten() {
        let name = entry.file_name().to_string_lossy().into_owned();
        if !valid_job_id(&name) || !entry.path().is_dir() {
            continue;
        }
        let meta_path = entry.path().join("meta.json");
        if !meta_path.is_file() || !entry.path().join("media_ids.json").is_file() {
            continue;
        }
        let Some(meta) = read_job_meta(jobs_dir, &name) else {
            continue;
        };
        if meta.get("id").and_then(Value::as_str) != Some(name.as_str()) {
            continue;
        }
        let status = meta
            .get("status")
            .and_then(Value::as_str)
            .unwrap_or_default()
            .to_string();
        if status != "queued" && status != "running" {
            continue;
        }
        let _ = update_job_meta(jobs_dir, &name, |obj| {
            obj.insert("status".into(), json!("interrupted"));
            obj.insert("current_media_id".into(), Value::Null);
            obj.insert("current_filename".into(), Value::Null);
            obj.insert("frames_done".into(), json!(0));
            obj.insert("frames_total".into(), json!(0));
            let _ = &now;
        });
    }
}

fn ensure_jobs_initialized(jobs_dir: &Path) {
    let key = jobs_dir.to_path_buf();
    let first = {
        let mut g = jobs_initialized_dirs().lock().unwrap();
        g.insert(key.clone())
    };
    if first {
        initialize_jobs_on_startup(jobs_dir);
    }
}

pub fn list_jobs(jobs_dir: &Path) -> Value {
    ensure_jobs_initialized(jobs_dir);
    let mut jobs: Vec<Value> = Vec::new();
    if let Ok(rd) = std::fs::read_dir(jobs_dir) {
        for dir in rd.flatten() {
            let name = dir.file_name().to_string_lossy().into_owned();
            if valid_job_id(&name) {
                if let Some(meta) = read_job_meta(jobs_dir, &name) {
                    jobs.push(meta);
                }
            }
        }
    }
    jobs.sort_by(|a, b| {
        b.get("created_at")
            .and_then(Value::as_str)
            .unwrap_or("")
            .cmp(a.get("created_at").and_then(Value::as_str).unwrap_or(""))
    });
    let active_count = jobs
        .iter()
        .filter(|j| {
            matches!(
                j.get("status").and_then(Value::as_str),
                Some("queued") | Some("running")
            )
        })
        .count();
    let banner_jobs: Vec<Value> = jobs
        .iter()
        .filter(|j| {
            matches!(
                j.get("status").and_then(Value::as_str),
                Some("completed") | Some("failed")
            ) && j.get("banner_dismissed").and_then(Value::as_bool) != Some(true)
        })
        .cloned()
        .collect();
    json!({"jobs": jobs, "active_count": active_count, "banner_jobs": banner_jobs})
}

fn read_results_map(jobs_dir: &Path, job_id: &str) -> HashMap<i32, Value> {
    let mut map = HashMap::new();
    let path = jobs_dir.join(job_id).join("results.jsonl");
    let Ok(mut f) = std::fs::File::open(&path) else {
        return map;
    };
    let mut text = String::new();
    if f.read_to_string(&mut text).is_err() {
        return map;
    }
    for line in text.lines() {
        let line = line.trim();
        if line.is_empty() {
            continue;
        }
        if let Ok(v) = serde_json::from_str::<Value>(line) {
            if let Some(mid) = v.get("media_id").and_then(Value::as_i64) {
                map.insert(mid as i32, v);
            }
        }
    }
    map
}

pub fn get_job_results(jobs_dir: &Path, job_id: &str) -> Option<Value> {
    let meta = read_job_meta(jobs_dir, job_id)?;
    let results_map = read_results_map(jobs_dir, job_id);
    let mut ordered: Vec<(i32, Value)> = results_map.into_iter().collect();
    ordered.sort_by_key(|(id, _)| *id);
    let mut results = Vec::new();
    let mut failed_ids = Vec::new();
    for (mid, rec) in ordered {
        if rec.get("status").and_then(Value::as_str) == Some("error") {
            failed_ids.push(mid);
        } else if let Some(tags) = rec.get("tags").and_then(Value::as_array) {
            if !tags.is_empty() {
                results.push(json!({"media_id": mid, "tags": tags}));
            }
        }
    }
    Some(json!({"job": meta, "results": results, "failed_ids": failed_ids}))
}

fn job_counts(records: &HashMap<i32, Value>) -> (i64, i64, i64, i64, bool) {
    let processed = records.len() as i64;
    let failed = records
        .values()
        .filter(|r| r.get("status").and_then(Value::as_str) == Some("error"))
        .count() as i64;
    let tagged = records
        .values()
        .filter(|r| {
            r.get("status").and_then(Value::as_str) == Some("ok")
                && r.get("has_new_tags").and_then(Value::as_bool) == Some(true)
        })
        .count() as i64;
    let skipped = (processed - tagged - failed).max(0);
    let has_pred = records.values().any(|r| {
        r.get("status").and_then(Value::as_str) == Some("ok")
            && r.get("tags")
                .and_then(Value::as_array)
                .map(|a| !a.is_empty())
                .unwrap_or(false)
    });
    (processed, tagged, skipped, failed, has_pred)
}

pub fn create_job_files(
    jobs_dir: &Path,
    media_ids: &[i32],
    snapshot: Value,
    initial_results: Option<&[Value]>,
    initial_local_checkpoints: Option<&HashMap<i32, LocalFrameCheckpointData>>,
    initial_external_checkpoints: Option<&HashMap<i32, ExternalFrameCheckpointData>>,
) -> Result<Value, String> {
    ensure_jobs_initialized(jobs_dir);
    let mut seen: HashSet<i32> = HashSet::new();
    let mut ordered: Vec<i32> = Vec::new();
    for id in media_ids {
        if seen.insert(*id) {
            ordered.push(*id);
        }
    }
    if ordered.is_empty() {
        return Err("bulk_modal.manual.empty_message".into());
    }
    let job_id = random_hex(16);
    let job_dir = jobs_dir.join(&job_id);
    std::fs::create_dir_all(&job_dir).map_err(|e| e.to_string())?;
    atomic_write_json(&job_dir.join("media_ids.json"), &json!(ordered))?;

    let mut completed: HashMap<i32, Value> = HashMap::new();
    if let Some(init) = initial_results {
        for item in init {
            let Some(mid) = item
                .get("media_id")
                .and_then(Value::as_i64)
                .map(|n| n as i32)
            else {
                continue;
            };
            if !seen.contains(&mid) {
                continue;
            }
            if item.get("status").and_then(Value::as_str) == Some("error") {
                completed.insert(
                    mid,
                    json!({"media_id": mid, "status": "error", "error": item.get("error").and_then(Value::as_str).unwrap_or("Error")}),
                );
            } else {
                let tag_names: Vec<String> = extract_tag_names(item.get("tags"));
                let has_new = item
                    .get("has_new_tags")
                    .and_then(Value::as_bool)
                    .unwrap_or(!tag_names.is_empty());
                completed.insert(
                    mid,
                    json!({"media_id": mid, "status": "ok", "tags": tag_names, "has_new_tags": has_new}),
                );
            }
        }
    }
    {
        let mut text = String::new();
        let mut ids: Vec<i32> = completed.keys().copied().collect();
        ids.sort();
        for id in ids {
            text.push_str(&serde_json::to_string(&completed[&id]).unwrap_or_default());
            text.push('\n');
        }
        std::fs::write(job_dir.join("results.jsonl"), text).map_err(|e| e.to_string())?;
    }
    // Promoted in-flight multi-frame work resumes from these checkpoints.
    let checkpoints_dir = job_dir.join("checkpoints");
    if let Some(ckpts) = initial_local_checkpoints {
        for (mid, (ts, scores)) in ckpts {
            if seen.contains(mid) && !completed.contains_key(mid) {
                save_local_frame_checkpoint(&checkpoints_dir, *mid, ts, scores);
            }
        }
    }
    if let Some(ckpts) = initial_external_checkpoints {
        for (mid, (ts, frame_tags)) in ckpts {
            if seen.contains(mid) && !completed.contains_key(mid) {
                save_external_frame_checkpoint(&checkpoints_dir, *mid, ts, frame_tags);
            }
        }
    }
    let (processed, tagged, skipped, failed, has_pred) = job_counts(&completed);
    let now = utc_now_iso();
    let already_done = (processed as usize) >= ordered.len();
    let meta = json!({
        "id": job_id,
        "status": if already_done { "completed" } else { "queued" },
        "created_at": now.clone(),
        "started_at": if already_done { json!(now.clone()) } else { Value::Null },
        "finished_at": if already_done { json!(now.clone()) } else { Value::Null },
        "updated_at": now,
        "banner_dismissed": false,
        "settings_snapshot": snapshot,
        "total": ordered.len(),
        "processed": processed,
        "tagged": tagged,
        "skipped": skipped,
        "failed": failed,
        "has_predictions": has_pred,
        "current_media_id": Value::Null,
        "current_filename": Value::Null,
        "frames_done": 0,
        "frames_total": 0,
        "error": Value::Null,
    });
    atomic_write_json(&job_dir.join("meta.json"), &meta)?;
    Ok(meta)
}

pub fn extract_tag_names(tags: Option<&Value>) -> Vec<String> {
    let mut out = Vec::new();
    if let Some(arr) = tags.and_then(Value::as_array) {
        for t in arr {
            let name = if let Some(s) = t.as_str() {
                s.to_string()
            } else {
                t.get("name")
                    .and_then(Value::as_str)
                    .unwrap_or_default()
                    .to_string()
            };
            if !name.is_empty() {
                out.push(name.replace(' ', "_"));
            }
        }
    }
    out
}

fn update_job_meta(
    jobs_dir: &Path,
    job_id: &str,
    mut updater: impl FnMut(&mut Map<String, Value>),
) -> Option<Value> {
    let mut meta = read_job_meta(jobs_dir, job_id)?;
    let obj = meta.as_object_mut()?;
    updater(obj);
    obj.insert("updated_at".into(), json!(utc_now_iso()));
    let out = meta.clone();
    let _ = atomic_write_json(&jobs_dir.join(job_id).join("meta.json"), &meta);
    Some(out)
}

// Cancel registry + foreground streams (used by predict-stream promotion).
fn cancel_registry() -> &'static Mutex<HashMap<String, Arc<AtomicBool>>> {
    static R: OnceLock<Mutex<HashMap<String, Arc<AtomicBool>>>> = OnceLock::new();
    R.get_or_init(|| Mutex::new(HashMap::new()))
}

struct StreamSession {
    media_ids: Vec<i32>,
    snapshot: Value,
    results: Mutex<HashMap<i32, Value>>,
    promoted: AtomicBool,
    promoted_job_id: Mutex<Option<String>>,
    /// In-flight multi-frame checkpoints (upstream `in_flight_checkpoints` /
    /// `in_flight_external_checkpoints`), carried into a promoted job.
    local_checkpoints: Mutex<HashMap<i32, LocalFrameCheckpointData>>,
    external_checkpoints: Mutex<HashMap<i32, ExternalFrameCheckpointData>>,
}

fn stream_registry() -> &'static Mutex<HashMap<String, Arc<StreamSession>>> {
    static R: OnceLock<Mutex<HashMap<String, Arc<StreamSession>>>> = OnceLock::new();
    R.get_or_init(|| Mutex::new(HashMap::new()))
}

pub fn register_foreground_stream(media_ids: &[i32], snapshot: Value) -> String {
    let stream_id = random_hex(16);
    stream_registry().lock().unwrap().insert(
        stream_id.clone(),
        Arc::new(StreamSession {
            media_ids: media_ids.to_vec(),
            snapshot,
            results: Mutex::new(HashMap::new()),
            promoted: AtomicBool::new(false),
            promoted_job_id: Mutex::new(None),
            local_checkpoints: Mutex::new(HashMap::new()),
            external_checkpoints: Mutex::new(HashMap::new()),
        }),
    );
    stream_id
}

pub fn unregister_foreground_stream(stream_id: &str) {
    stream_registry().lock().unwrap().remove(stream_id);
}

pub fn stream_record_result(stream_id: &str, media_id: i32, tags: &[PredictedTag], has_new: bool) {
    if let Some(s) = stream_registry().lock().unwrap().get(stream_id).cloned() {
        let names: Vec<String> = tags.iter().map(|t| t.name.replace(' ', "_")).collect();
        s.results.lock().unwrap().insert(
            media_id,
            json!({"media_id": media_id, "status": "ok", "tags": names, "has_new_tags": has_new}),
        );
        s.local_checkpoints.lock().unwrap().remove(&media_id);
        s.external_checkpoints.lock().unwrap().remove(&media_id);
    }
}

pub fn stream_record_error(stream_id: &str, media_id: i32, error: &str) {
    if let Some(s) = stream_registry().lock().unwrap().get(stream_id).cloned() {
        s.results.lock().unwrap().insert(
            media_id,
            json!({"media_id": media_id, "status": "error", "error": error}),
        );
        s.local_checkpoints.lock().unwrap().remove(&media_id);
        s.external_checkpoints.lock().unwrap().remove(&media_id);
    }
}

pub fn stream_update_local_checkpoint(
    stream_id: &str,
    media_id: i32,
    timestamps: &[f64],
    scores: &[Vec<f32>],
) {
    if timestamps.len() <= 1 {
        return;
    }
    if let Some(s) = stream_registry().lock().unwrap().get(stream_id).cloned() {
        s.local_checkpoints
            .lock()
            .unwrap()
            .insert(media_id, (timestamps.to_vec(), scores.to_vec()));
    }
}

pub fn stream_update_external_checkpoint(
    stream_id: &str,
    media_id: i32,
    timestamps: &[f64],
    frame_tags: &[Vec<PredictedTag>],
) {
    if timestamps.len() <= 1 {
        return;
    }
    if let Some(s) = stream_registry().lock().unwrap().get(stream_id).cloned() {
        s.external_checkpoints
            .lock()
            .unwrap()
            .insert(media_id, (timestamps.to_vec(), frame_tags.to_vec()));
    }
}

pub type PromotionSnapshot = (
    Vec<Value>,
    HashMap<i32, LocalFrameCheckpointData>,
    HashMap<i32, ExternalFrameCheckpointData>,
);

/// Upstream `snapshot_for_promotion`: completed results plus in-flight
/// checkpoints for media that have not completed yet.
pub fn stream_snapshot_for_promotion(stream_id: &str) -> Option<PromotionSnapshot> {
    let s = stream_registry().lock().unwrap().get(stream_id).cloned()?;
    let results: Vec<Value> = s.results.lock().unwrap().values().cloned().collect();
    let completed: HashSet<i32> = s.results.lock().unwrap().keys().copied().collect();
    let local = s
        .local_checkpoints
        .lock()
        .unwrap()
        .iter()
        .filter(|(mid, _)| !completed.contains(mid))
        .map(|(mid, v)| (*mid, v.clone()))
        .collect();
    let external = s
        .external_checkpoints
        .lock()
        .unwrap()
        .iter()
        .filter(|(mid, _)| !completed.contains(mid))
        .map(|(mid, v)| (*mid, v.clone()))
        .collect();
    Some((results, local, external))
}

pub fn stream_is_promoted(stream_id: &str) -> bool {
    stream_registry()
        .lock()
        .unwrap()
        .get(stream_id)
        .map(|s| s.promoted.load(Ordering::SeqCst))
        .unwrap_or(false)
}

#[derive(Debug)]
pub enum PromoteError {
    NotFound,
    Other(String),
}

/// Async promote (preferred): resolves jobs dir from live settings.
pub async fn promote_stream_async(
    state: &Arc<crate::AppState>,
    stream_id: &str,
) -> Result<Value, PromoteError> {
    let session = stream_registry()
        .lock()
        .unwrap()
        .get(stream_id)
        .cloned()
        .ok_or(PromoteError::NotFound)?;
    let jobs_dir = state.settings.read().await.ai_tagger_jobs_dir();
    if let Some(job_id) = session.promoted_job_id.lock().unwrap().clone() {
        if let Some(meta) = read_job_meta(&jobs_dir, &job_id) {
            return Ok(meta);
        }
    }
    session.promoted.store(true, Ordering::SeqCst);
    let (initial, local_ckpts, external_ckpts) =
        stream_snapshot_for_promotion(stream_id).unwrap_or_default();
    let meta = create_job_files(
        &jobs_dir,
        &session.media_ids,
        session.snapshot.clone(),
        Some(&initial),
        Some(&local_ckpts),
        Some(&external_ckpts),
    )
    .map_err(PromoteError::Other)?;
    let job_id = meta
        .get("id")
        .and_then(Value::as_str)
        .unwrap_or_default()
        .to_string();
    *session.promoted_job_id.lock().unwrap() = Some(job_id.clone());
    if meta.get("status").and_then(Value::as_str) == Some("queued") {
        enqueue_job(state, &job_id);
    }
    Ok(meta)
}

pub fn job_cancel_flag(job_id: &str) -> Arc<AtomicBool> {
    let mut g = cancel_registry().lock().unwrap();
    g.entry(job_id.to_string())
        .or_insert_with(|| Arc::new(AtomicBool::new(false)))
        .clone()
}

pub fn cancel_job(jobs_dir: &Path, job_id: &str) -> Option<Value> {
    let meta = read_job_meta(jobs_dir, job_id)?;
    let status = meta
        .get("status")
        .and_then(Value::as_str)
        .unwrap_or_default()
        .to_string();
    if status == "queued" {
        // Remove from pending queue if present; worker re-checks status.
        let now = utc_now_iso();
        return update_job_meta(jobs_dir, job_id, |obj| {
            obj.insert("status".into(), json!("cancelled"));
            obj.insert("finished_at".into(), json!(now));
            obj.insert("current_media_id".into(), Value::Null);
            obj.insert("current_filename".into(), Value::Null);
        });
    }
    if status == "running" {
        job_cancel_flag(job_id).store(true, Ordering::SeqCst);
        return Some(meta);
    }
    Some(meta)
}

pub fn dismiss_banner(jobs_dir: &Path, job_id: &str) -> Option<Value> {
    update_job_meta(jobs_dir, job_id, |obj| {
        obj.insert("banner_dismissed".into(), json!(true));
    })
}

pub fn delete_job(jobs_dir: &Path, job_id: &str) -> Result<(), DeleteJobError> {
    let meta = read_job_meta(jobs_dir, job_id).ok_or(DeleteJobError::NotFound)?;
    let status = meta
        .get("status")
        .and_then(Value::as_str)
        .unwrap_or_default()
        .to_string();
    if status == "queued" || status == "running" {
        return Err(DeleteJobError::Active);
    }
    cancel_registry().lock().unwrap().remove(job_id);
    let _ = std::fs::remove_dir_all(jobs_dir.join(job_id));
    Ok(())
}

#[derive(Debug)]
pub enum DeleteJobError {
    NotFound,
    Active,
}

pub fn job_model_in_use(jobs_dir: &Path, model: &str) -> bool {
    let listing = list_jobs(jobs_dir);
    if let Some(jobs) = listing.get("jobs").and_then(Value::as_array) {
        for j in jobs {
            let status = j.get("status").and_then(Value::as_str).unwrap_or_default();
            if (status == "queued" || status == "running")
                && j.get("settings_snapshot")
                    .and_then(|s| s.get("model_name"))
                    .and_then(Value::as_str)
                    == Some(model)
            {
                return true;
            }
        }
    }
    false
}

// Worker: single sequential tokio task fed by an unbounded channel.
fn job_sender() -> &'static Mutex<Option<tokio::sync::mpsc::UnboundedSender<String>>> {
    static S: OnceLock<Mutex<Option<tokio::sync::mpsc::UnboundedSender<String>>>> = OnceLock::new();
    S.get_or_init(|| Mutex::new(None))
}

pub fn enqueue_job(state: &Arc<crate::AppState>, job_id: &str) {
    let mut slot = job_sender().lock().unwrap();
    if slot.is_none() {
        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel::<String>();
        let st = state.clone();
        tokio::spawn(async move {
            while let Some(id) = rx.recv().await {
                run_job(st.clone(), &id).await;
            }
        });
        *slot = Some(tx);
    }
    if let Some(tx) = slot.as_ref() {
        let _ = tx.send(job_id.to_string());
    }
}

pub async fn resume_job(state: &Arc<crate::AppState>, job_id: &str) -> Result<Value, String> {
    let jobs_dir = state.settings.read().await.ai_tagger_jobs_dir();
    ensure_jobs_initialized(&jobs_dir);
    let meta = read_job_meta(&jobs_dir, job_id)
        .ok_or_else(|| "admin.ai_tagger.error_job_not_found".to_string())?;
    let status = meta
        .get("status")
        .and_then(Value::as_str)
        .unwrap_or_default()
        .to_string();
    if !["interrupted", "cancelled", "failed"].contains(&status.as_str()) {
        return Err("admin.ai_tagger.error_job_cannot_resume".into());
    }
    let snap = meta
        .get("settings_snapshot")
        .cloned()
        .unwrap_or_else(|| json!({}));
    let wd = state.settings.read().await.wd_tagger_settings();
    let ctx = tagger_ctx(state).await;
    if snap
        .get("external_enabled")
        .and_then(Value::as_bool)
        .unwrap_or(false)
    {
        let url = snap
            .get("external_url")
            .and_then(Value::as_str)
            .unwrap_or_default();
        validate_external_url(url).map_err(|e| e.message_key().to_string())?;
    } else {
        let model = snap
            .get("model_name")
            .and_then(Value::as_str)
            .unwrap_or_default();
        if !is_valid_model(&ctx, model) {
            return Err("admin.ai_tagger.error_model_unavailable".into());
        }
        if !is_model_downloaded(&ctx, model) {
            return Err("admin.ai_tagger.error_model_not_downloaded".into());
        }
    }
    let _ = wd;
    let media_ids_path = jobs_dir.join(job_id).join("media_ids.json");
    if !media_ids_path.exists() {
        return Err("admin.ai_tagger.error_job_data_missing".into());
    }
    let records = read_results_map(&jobs_dir, job_id);
    let media_ids: Vec<i32> = serde_json::from_str::<Value>(
        &std::fs::read_to_string(&media_ids_path).map_err(|e| e.to_string())?,
    )
    .ok()
    .and_then(|v| v.as_array().cloned())
    .unwrap_or_default()
    .iter()
    .filter_map(Value::as_i64)
    .map(|n| n as i32)
    .collect();
    let now = utc_now_iso();
    if records.len() >= media_ids.len() && !media_ids.is_empty() {
        return Ok(update_job_meta(&jobs_dir, job_id, |obj| {
            obj.insert("status".into(), json!("completed"));
            obj.insert("finished_at".into(), json!(now.clone()));
            obj.insert("error".into(), Value::Null);
        })
        .unwrap_or(meta));
    }
    job_cancel_flag(job_id).store(false, Ordering::SeqCst);
    let out = update_job_meta(&jobs_dir, job_id, |obj| {
        obj.insert("status".into(), json!("queued"));
        obj.insert("error".into(), Value::Null);
        obj.insert("finished_at".into(), Value::Null);
        obj.insert("banner_dismissed".into(), json!(false));
    })
    .ok_or_else(|| "admin.ai_tagger.error_job_not_found".to_string())?;
    enqueue_job(state, job_id);
    Ok(out)
}

pub async fn tagger_ctx(state: &Arc<crate::AppState>) -> TaggerCtx {
    let s = state.settings.read().await;
    TaggerCtx {
        models_dir: s.models_dir(),
        custom_models_dir: s.custom_models_dir(),
        data_dir: s.data_dir(),
    }
}

/// Finds the on-disk file for a media filename (upstream find_media_file).
pub fn find_media_file(
    original_dir: &Path,
    filename: &str,
    rel_path: &str,
    base_dir: &Path,
) -> Option<PathBuf> {
    let rel = rel_path.replace('\\', "/");
    if !rel.is_empty() {
        let p = base_dir.join(&rel);
        if p.exists() {
            return Some(p);
        }
    }
    let direct = original_dir.join(filename);
    if direct.exists() {
        return Some(direct);
    }
    // rglob fallback (bounded walk).
    fn walk(dir: &Path, filename: &str, depth: usize) -> Option<PathBuf> {
        if depth > 6 {
            return None;
        }
        let Ok(rd) = std::fs::read_dir(dir) else {
            return None;
        };
        for e in rd.flatten() {
            let p = e.path();
            if p.is_file()
                && p.file_name()
                    .map(|n| n.to_string_lossy() == filename)
                    .unwrap_or(false)
            {
                return Some(p);
            }
            if p.is_dir() {
                if let Some(found) = walk(&p, filename, depth + 1) {
                    return Some(found);
                }
            }
        }
        None
    }
    walk(original_dir, filename, 0)
}

#[derive(Clone)]
pub struct PredictOneParams {
    pub general_threshold: f64,
    pub character_threshold: f64,
    pub hide_rating_tags: bool,
    pub character_tags_first: bool,
    pub model_name: String,
    pub blacklisted_tags: Vec<String>,
    pub blacklisted_categories: Vec<String>,
    /// Resume data for an interrupted multi-frame prediction. A variant
    /// that does not match the active mode (local vs external) is ignored,
    /// mirroring upstream clearing the checkpoint on mode fallback.
    pub frame_checkpoint: Option<Arc<FrameCheckpoint>>,
    /// `(frames_done, frames_total)` progress for multi-frame files.
    pub on_frame_progress: Option<Arc<dyn Fn(i64, i64) + Send + Sync>>,
    /// Checkpoint sink fired with progress (initial + after each batch).
    pub on_frame_checkpoint: Option<Arc<dyn Fn(FrameCheckpoint) + Send + Sync>>,
}

pub enum PredictError {
    /// (http status, detail)
    Http(u16, String),
}

impl PredictError {
    pub fn into_response(self) -> axum::response::Response {
        use axum::response::IntoResponse;
        let (status, detail) = match self {
            PredictError::Http(s, d) => (s, d),
        };
        (
            axum::http::StatusCode::from_u16(status)
                .unwrap_or(axum::http::StatusCode::INTERNAL_SERVER_ERROR),
            axum::Json(json!({"detail": detail})),
        )
            .into_response()
    }
}

/// Shared predict pipeline for one media row: external first when enabled
/// (with local fallback on unreachable/timeout when configured), else local.
/// Returns final postprocessed tags + model used.
#[allow(clippy::too_many_arguments)]
pub async fn predict_media(
    state: &Arc<crate::AppState>,
    media_id: i32,
    params: &PredictOneParams,
    wd_override: Option<&Value>,
) -> Result<(Vec<PredictedTag>, String), PredictError> {
    let pool = match state.pool.read().await.clone() {
        Some(p) => p,
        None => {
            return Err(PredictError::Http(
                503,
                "Database not initialized. Please complete onboarding first.".into(),
            ))
        }
    };
    let media = crate::api::fetch_media_by_id(&pool, media_id)
        .await
        .ok_or_else(|| PredictError::Http(404, "common.media_not_found".into()))?;
    let (base_dir, original_dir, wd_owned) = {
        let s = state.settings.read().await;
        (
            s.base_dir.clone(),
            s.original_dir(),
            wd_override
                .cloned()
                .unwrap_or_else(|| s.wd_tagger_settings()),
        )
    };
    let wd = &wd_owned;
    let file_path = find_media_file(&original_dir, &media.filename, &media.path, &base_dir)
        .ok_or_else(|| PredictError::Http(404, "common.media_not_found".into()))?;

    let ctx = tagger_ctx(state).await;
    let ext = wd.get("external").cloned().unwrap_or_else(|| json!({}));
    let ext_enabled = ext.get("enabled").and_then(Value::as_bool).unwrap_or(false);
    let duration = media.duration;
    let is_video = media.file_type == "video";

    let multi = {
        let (_, dedup) = state.settings.read().await.near_duplicate_settings();
        multi_frame_settings(wd, dedup)
    };

    if ext_enabled {
        validate_external_url(ext_str(&ext, "url", ""))
            .map_err(|e| PredictError::Http(400, e.message_key().to_string()))?;
        let provider = ext_str(&ext, "provider", PROVIDER_BLOMBOORU_TAGGER).to_string();
        let effective_model = if provider == PROVIDER_BLOMBOORU_TAGGER {
            let m = params.model_name.trim().to_string();
            let m = if m.is_empty() {
                ext_str(&ext, "model_name", "").trim().to_string()
            } else {
                m
            };
            if m.is_empty() {
                return Err(PredictError::Http(
                    400,
                    "admin.ai_tagger.error_external_model_required".into(),
                ));
            }
            m
        } else {
            provider.clone()
        };
        let ext_resume;
        let ext_resume_ref = match &params.frame_checkpoint {
            Some(c) => match &**c {
                FrameCheckpoint::External(ec) => {
                    ext_resume = ec.clone();
                    Some(&ext_resume)
                }
                FrameCheckpoint::Local { .. } => None,
            },
            None => None,
        };
        let noop_progress = |_: i64, _: i64| {};
        let progress_ext: &(dyn Fn(i64, i64) + Send + Sync) = match &params.on_frame_progress {
            Some(f) => f.as_ref(),
            None => &noop_progress,
        };
        let checkpoint_sink = params.on_frame_checkpoint.clone();
        let checkpoint_ext = move |ts: &[f64], frame_tags: &[Vec<PredictedTag>]| {
            if let Some(sink) = &checkpoint_sink {
                sink(FrameCheckpoint::External(ExternalFrameCheckpoint {
                    timestamps: ts.to_vec(),
                    frame_tags: frame_tags.to_vec(),
                }));
            }
        };
        match predict_external_file_checkpointed(
            &ext,
            &file_path,
            duration,
            is_video,
            &effective_model,
            params.general_threshold,
            params.character_threshold,
            params.character_tags_first,
            &multi,
            Some(&pool),
            ext_resume_ref,
            progress_ext,
            &checkpoint_ext,
        )
        .await
        {
            Ok(raw) => {
                let final_tags = postprocess_predicted_tags(
                    &pool,
                    raw,
                    &params.blacklisted_tags,
                    &params.blacklisted_categories,
                )
                .await;
                return Ok((final_tags, effective_model));
            }
            Err(e) => {
                let can_fb = ext
                    .get("fallback_to_local")
                    .and_then(Value::as_bool)
                    .unwrap_or(false)
                    && e.is_fallbackable();
                if can_fb {
                    let local_model = wd
                        .get("model_name")
                        .and_then(Value::as_str)
                        .unwrap_or(DEFAULT_MODEL_NAME)
                        .to_string();
                    let local_model = if is_valid_model(&ctx, &local_model)
                        && is_model_downloaded(&ctx, &local_model)
                    {
                        local_model
                    } else {
                        DEFAULT_MODEL_NAME.to_string()
                    };
                    if is_valid_model(&ctx, &local_model) && is_model_downloaded(&ctx, &local_model)
                    {
                        // fall through to local below with local_model
                        return predict_local(
                            state,
                            &ctx,
                            wd,
                            &file_path,
                            &local_model,
                            params,
                            &multi,
                            duration,
                            is_video,
                        )
                        .await;
                    }
                }
                return Err(PredictError::Http(
                    e.http_status(),
                    e.message_key().to_string(),
                ));
            }
        }
    }

    if !is_valid_model(&ctx, &params.model_name) {
        return Err(PredictError::Http(
            400,
            "admin.ai_tagger.error_unknown_model".into(),
        ));
    }
    predict_local(
        state,
        &ctx,
        wd,
        &file_path,
        &params.model_name,
        params,
        &multi,
        duration,
        is_video,
    )
    .await
}

#[allow(clippy::too_many_arguments)]
async fn predict_local(
    state: &Arc<crate::AppState>,
    ctx: &TaggerCtx,
    wd: &Value,
    file_path: &Path,
    model: &str,
    params: &PredictOneParams,
    multi: &MultiFrameSettings,
    duration: Option<f64>,
    is_video: bool,
) -> Result<(Vec<PredictedTag>, String), PredictError> {
    // Upstream ensure_loaded() downloads missing built-in models on demand.
    if !is_custom_model_id(model) && !is_model_downloaded(ctx, model) {
        let svc = state.ai_tagger.clone();
        let (task, is_new) = svc.register_download(model);
        if is_new {
            let mdl = model.to_string();
            let task2 = task.clone();
            let svc2 = svc.clone();
            let ctx2 = ctx.clone();
            let wd2 = wd.clone();
            tokio::spawn(async move {
                let r = download_model_http(svc2.clone(), ctx2, wd2, &mdl, task2.clone()).await;
                task2.done.store(true, Ordering::SeqCst);
                svc2.unregister_download(&mdl);
                if let Err(e) = r {
                    tracing::error!("AI tagger model download failed: {e}");
                }
            });
        }
        let mut rx = task.subscribe();
        let mut last_err: Option<String> = None;
        while let Some(ev) = rx.recv().await {
            match ev.get("type").and_then(Value::as_str) {
                Some("complete") => {
                    last_err = None;
                    break;
                }
                Some("error") => {
                    last_err = Some(
                        ev.get("error")
                            .and_then(Value::as_str)
                            .unwrap_or("model download failed")
                            .to_string(),
                    );
                    break;
                }
                Some("cancelled") => {
                    last_err = Some("model download cancelled".into());
                    break;
                }
                _ => continue,
            }
        }
        if let Some(e) = last_err {
            return Err(PredictError::Http(
                500,
                format!("Error predicting tags: {e}"),
            ));
        }
        if !is_model_downloaded(ctx, model) {
            return Err(PredictError::Http(
                500,
                format!("Error predicting tags: model '{model}' is not downloaded"),
            ));
        }
    }
    let svc = state.ai_tagger.clone();
    let ctx2 = ctx.clone();
    let wd2 = wd.clone();
    let fp = file_path.to_path_buf();
    let model_owned = model.to_string();
    let pp = PredictParams {
        general_threshold: params.general_threshold,
        character_threshold: params.character_threshold,
        hide_rating_tags: params.hide_rating_tags,
        character_tags_first: params.character_tags_first,
        config_override: None,
    };
    let multi2 = multi.clone();
    let local_resume: Option<(Vec<f64>, Vec<Vec<f32>>)> = match &params.frame_checkpoint {
        Some(c) => match &**c {
            FrameCheckpoint::Local { timestamps, scores } => {
                Some((timestamps.clone(), scores.clone()))
            }
            FrameCheckpoint::External(_) => None,
        },
        None => None,
    };
    let progress_local = params
        .on_frame_progress
        .clone()
        .unwrap_or_else(|| Arc::new(|_: i64, _: i64| {}) as Arc<dyn Fn(i64, i64) + Send + Sync>);
    let checkpoint_local = params.on_frame_checkpoint.clone().unwrap_or_else(|| {
        Arc::new(|_: FrameCheckpoint| {}) as Arc<dyn Fn(FrameCheckpoint) + Send + Sync>
    });
    let raw = tokio::task::spawn_blocking(move || {
        svc.predict_file_blocking_checkpointed(
            &ctx2,
            &wd2,
            &model_owned,
            &fp,
            &pp,
            &multi2,
            duration,
            is_video,
            local_resume.as_ref(),
            progress_local.as_ref(),
            &move |ts: &[f64], scores: &[Vec<f32>]| {
                checkpoint_local(FrameCheckpoint::Local {
                    timestamps: ts.to_vec(),
                    scores: scores.to_vec(),
                });
            },
        )
    })
    .await
    .map_err(|e| PredictError::Http(500, format!("Error predicting tags: {e}")))?
    .map_err(|e| PredictError::Http(500, format!("Error predicting tags: {e}")))?;
    let pool = state.pool.read().await.clone().ok_or_else(|| {
        PredictError::Http(
            503,
            "Database not initialized. Please complete onboarding first.".into(),
        )
    })?;
    let final_tags = postprocess_predicted_tags(
        &pool,
        raw,
        &params.blacklisted_tags,
        &params.blacklisted_categories,
    )
    .await;
    Ok((final_tags, model.to_string()))
}

/// Number of media items a bulk loop feeds to the local still-image batch
/// pipeline per chunk. Decode/preprocess run in parallel across the chunk,
/// then the prepared frames are run through the model in configured batches.
/// A larger chunk keeps decode workers busy across inference and lets the
/// configured batch size actually be reached; the single-frame streaming path
/// only holds one prepared frame per worker, and the multi-frame path is
/// bounded by the chunk size.
pub const STILL_BATCH_CHUNK: usize = 16;

/// Chunk used by background jobs, which are throughput-oriented (no
/// interactive progress requirement) and can pipeline more decoded frames.
pub const STILL_JOB_CHUNK: usize = 32;

/// Outcome of one media item in a batched local still-image prediction.
pub enum BatchedPredictOutcome {
    /// Not eligible for the batch fast path (video/GIF, external provider
    /// enabled, model not downloaded yet): run `predict_media` instead.
    Fallback,
    Ok(Vec<PredictedTag>, String),
    Err(PredictError),
}

fn decode_worker_count() -> usize {
    std::thread::available_parallelism()
        .map(|n| n.get())
        .unwrap_or(4)
        .clamp(1, 4)
}

/// Minimal media fields needed by the still batch pipeline and the SSE
/// preflight, fetched for many ids in one query instead of one query per id.
pub struct MediaBasics {
    pub filename: String,
    pub file_type: String,
    pub path: String,
}

pub async fn fetch_media_basics(pool: &PgPool, ids: &[i32]) -> HashMap<i32, MediaBasics> {
    if ids.is_empty() {
        return HashMap::new();
    }
    let rows: Vec<(i32, String, String, String)> = sqlx::query_as(
        "SELECT id, filename, file_type::text, path FROM blombooru_media WHERE id = ANY($1)",
    )
    .bind(ids)
    .fetch_all(pool)
    .await
    .unwrap_or_default();
    rows.into_iter()
        .map(|(id, filename, file_type, path)| {
            (
                id,
                MediaBasics {
                    filename,
                    file_type,
                    path,
                },
            )
        })
        .collect()
}

/// Batched local fast path for still images used by the bulk predict
/// endpoints and the background job runner. Ineligible items come back as
/// `Fallback` so the caller can run the regular per-media pipeline.
///
/// Eligible items are decoded and preprocessed in parallel on CPU worker
/// threads, then all prepared frames are inferred together (adaptive batching
/// inside `infer_batches`, which also halves on GPU OOM) while holding the
/// global inference lock for the model run.
pub async fn predict_stills_batch(
    state: &Arc<crate::AppState>,
    media_ids: &[i32],
    params: &PredictOneParams,
) -> Vec<BatchedPredictOutcome> {
    let mut out: Vec<BatchedPredictOutcome> = Vec::with_capacity(media_ids.len());
    out.resize_with(media_ids.len(), || BatchedPredictOutcome::Fallback);
    if media_ids.is_empty() {
        return out;
    }
    let pool = match state.pool.read().await.clone() {
        Some(p) => p,
        None => {
            for o in out.iter_mut() {
                *o = BatchedPredictOutcome::Err(PredictError::Http(
                    503,
                    "Database not initialized. Please complete onboarding first.".into(),
                ));
            }
            return out;
        }
    };
    let (base_dir, original_dir, wd) = {
        let s = state.settings.read().await;
        (s.base_dir.clone(), s.original_dir(), s.wd_tagger_settings())
    };
    // External provider (including remote/fallback semantics): keep the
    // existing per-media pipeline.
    if wd
        .get("external")
        .and_then(|e| e.get("enabled"))
        .and_then(Value::as_bool)
        .unwrap_or(false)
    {
        return out;
    }
    let ctx = tagger_ctx(state).await;
    let model = params.model_name.clone();
    if !is_valid_model(&ctx, &model) {
        for o in out.iter_mut() {
            *o = BatchedPredictOutcome::Err(PredictError::Http(
                400,
                "admin.ai_tagger.error_unknown_model".into(),
            ));
        }
        return out;
    }
    // Let predict_media handle on-demand model downloads (and any pending
    // download wait), so the first chunk falls back and later chunks batch.
    if !is_model_downloaded(&ctx, &model) {
        return out;
    }

    let mut eligible: Vec<(usize, i32, PathBuf)> = Vec::new();
    let basics = fetch_media_basics(&pool, media_ids).await;
    for (i, media_id) in media_ids.iter().enumerate() {
        let Some(row) = basics.get(media_id) else {
            out[i] = BatchedPredictOutcome::Err(PredictError::Http(
                404,
                "common.media_not_found".into(),
            ));
            continue;
        };
        let is_gif = Path::new(&row.filename)
            .extension()
            .map(|e| e.eq_ignore_ascii_case("gif"))
            .unwrap_or(false);
        if row.file_type != "image" || is_gif {
            continue;
        }
        match find_media_file(&original_dir, &row.filename, &row.path, &base_dir) {
            Some(path) => eligible.push((i, *media_id, path)),
            None => {
                out[i] = BatchedPredictOutcome::Err(PredictError::Http(
                    404,
                    "common.media_not_found".into(),
                ));
            }
        }
    }
    if eligible.is_empty() {
        return out;
    }

    let eligible_ids: Vec<(usize, i32)> = eligible.iter().map(|(i, mid, _)| (*i, *mid)).collect();
    let eligible_for_err = eligible_ids.clone();
    let svc = state.ai_tagger.clone();
    let ctx2 = ctx.clone();
    let wd2 = wd.clone();
    let model2 = model.clone();
    let multi = {
        let (_, dedup) = state.settings.read().await.near_duplicate_settings();
        multi_frame_settings(&wd, dedup)
    };
    let general_threshold = params.general_threshold;
    let character_threshold = params.character_threshold;
    let hide_rating_tags = params.hide_rating_tags;
    let character_tags_first = params.character_tags_first;

    let blocking = tokio::task::spawn_blocking(
        move || -> Result<
            Vec<(usize, i32, Result<Vec<PredictedTag>, String>)>,
            Vec<(usize, i32, String)>,
        > {
            let all_failed = |detail: String| -> Vec<(usize, i32, String)> {
                eligible_ids
                    .iter()
                    .map(|(out_idx, mid)| (*out_idx, *mid, detail.clone()))
                    .collect()
            };
            if let Err(e) = svc.ensure_loaded_blocking(&ctx2, &wd2, &model2) {
                return Err(all_failed(format!("Error predicting tags: {e}")));
            }
            let _inference_guard = svc.inference_lock.lock().unwrap();
            if let Err(e) = svc.ensure_loaded_blocking(&ctx2, &wd2, &model2) {
                return Err(all_failed(format!("Error predicting tags: {e}")));
            }
            let (meta, tags, _provider) = match svc.loaded_meta_snapshot(&model2) {
                Ok(v) => v,
                Err(e) => return Err(all_failed(format!("Error predicting tags: {e}"))),
            };
            let cfg = svc.resolve_loaded_config(&ctx2, &wd2, &model2, None);
            let consistency = multi.consistency();

            // Decode + preprocess the chunk in parallel on bounded worker
            // threads: this CPU work used to run serially while the GPU sat
            // idle between model runs. When batches are single-frame (the
            // common GPU config) workers stream frames to the inference thread,
            // so decoding remaining images overlaps with GPU inference.
            let n = eligible.len();
            let workers = decode_worker_count().min(n);
            let single_frame_batch = meta.fixed_batch_one || cfg.batch_size <= 1;
            let mut probs_by_pos: Vec<Option<Vec<f32>>> = (0..n).map(|_| None).collect();
            let mut item_errors: Vec<Option<String>> = (0..n).map(|_| None).collect();

            if single_frame_batch {
                let (tx_dec, rx_dec) = std::sync::mpsc::sync_channel::<(
                    usize,
                    Result<(Vec<f32>, Vec<usize>), String>,
                )>(workers.max(1));
                let next = std::sync::atomic::AtomicUsize::new(0);
                let next_ref = &next;
                let eligible_ref = &eligible;
                let cfg_ref = &cfg;
                let meta_ref = &meta;
                std::thread::scope(|scope| {
                    for _ in 0..workers {
                        let tx = tx_dec.clone();
                        scope.spawn(move || loop {
                            let i = next_ref.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                            if i >= n {
                                break;
                            }
                            let (_, _, path) = &eligible_ref[i];
                            let res = decode_still_file(path)
                                .map(|img| prepare_image(&img, cfg_ref, meta_ref.is_nchw));
                            if tx.send((i, res)).is_err() {
                                break;
                            }
                        });
                    }
                    drop(tx_dec);
                    while let Ok((i, res)) = rx_dec.recv() {
                        match res {
                            Err(e) => {
                                item_errors[i] = Some(format!("Error predicting tags: {e}"));
                            }
                            Ok((vals, d)) => {
                                let mut frame_probs: Vec<Vec<f32>> = Vec::with_capacity(1);
                                let res = svc.infer_and_postprocess_progress(
                                    &model2,
                                    &cfg,
                                    std::slice::from_ref(&vals),
                                    &d,
                                    true,
                                    &mut |batch_probs| frame_probs.extend(batch_probs),
                                );
                                match res {
                                    Ok(_) if frame_probs.len() == 1 => {
                                        probs_by_pos[i] =
                                            Some(std::mem::take(&mut frame_probs[0]));
                                    }
                                    Ok(_) => {
                                        item_errors[i] = Some(format!(
                                            "Error predicting tags: model returned {} rows for 1 frame",
                                            frame_probs.len()
                                        ));
                                    }
                                    Err(e) => {
                                        item_errors[i] =
                                            Some(format!("Error predicting tags: {e}"));
                                    }
                                }
                            }
                        }
                    }
                });
            } else {
                let decoded: std::sync::Mutex<
                    Vec<(usize, Result<(Vec<f32>, Vec<usize>), String>)>,
                > = std::sync::Mutex::new(Vec::with_capacity(n));
                let next = std::sync::atomic::AtomicUsize::new(0);
                std::thread::scope(|scope| {
                    for _ in 0..workers {
                        scope.spawn(|| loop {
                            let i = next.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                            if i >= n {
                                break;
                            }
                            let (_, _, path) = &eligible[i];
                            let res = decode_still_file(path)
                                .map(|img| prepare_image(&img, &cfg, meta.is_nchw));
                            decoded.lock().unwrap().push((i, res));
                        });
                    }
                });
                let mut decoded = decoded.into_inner().unwrap();
                decoded.sort_by_key(|(i, _)| *i);

                let mut prepared: Vec<Vec<f32>> = Vec::new();
                let mut owners: Vec<usize> = Vec::new();
                let mut dims: Vec<usize> = Vec::new();
                for (i, res) in decoded {
                    match res {
                        Ok((vals, d)) => {
                            if dims.is_empty() {
                                dims = d;
                            }
                            prepared.push(vals);
                            owners.push(i);
                        }
                        Err(e) => {
                            item_errors[i] = Some(format!("Error predicting tags: {e}"));
                        }
                    }
                }
                if !prepared.is_empty() {
                    let mut all_probs: Vec<Vec<f32>> = Vec::with_capacity(prepared.len());
                    let res = svc.infer_and_postprocess_progress(
                        &model2,
                        &cfg,
                        &prepared,
                        &dims,
                        meta.fixed_batch_one,
                        &mut |batch_probs| all_probs.extend(batch_probs),
                    );
                    drop(prepared);
                    match res {
                        Ok(_) if all_probs.len() == owners.len() => {
                            for (k, i) in owners.iter().enumerate() {
                                probs_by_pos[*i] = Some(std::mem::take(&mut all_probs[k]));
                            }
                        }
                        Ok(_) => {
                            let msg = format!(
                                "Error predicting tags: model returned {} rows for {} frames",
                                all_probs.len(),
                                owners.len()
                            );
                            for i in &owners {
                                item_errors[*i] = Some(msg.clone());
                            }
                        }
                        Err(e) => {
                            let msg = format!("Error predicting tags: {e}");
                            for i in &owners {
                                item_errors[*i] = Some(msg.clone());
                            }
                        }
                    }
                }
            }

            let mut results: Vec<(usize, i32, Result<Vec<PredictedTag>, String>)> =
                Vec::with_capacity(n);
            for (pos, (out_idx, media_id, _)) in eligible.iter().enumerate() {
                let outcome: Result<Vec<PredictedTag>, String> = if let Some(e) = &item_errors[pos]
                {
                    Err(e.clone())
                } else if let Some(row) = probs_by_pos[pos].take() {
                    Ok(aggregate_frame_scores(
                        &tags,
                        std::slice::from_ref(&row),
                        general_threshold,
                        character_threshold,
                        consistency,
                        hide_rating_tags,
                        character_tags_first,
                    ))
                } else {
                    Err("Error predicting tags: missing model output".into())
                };
                results.push((*out_idx, *media_id, outcome));
            }
            Ok(results)
        },
    )
    .await;

    match blocking {
        Ok(Ok(results)) => {
            // Load the tag/alias/implication tables once for the whole chunk
            // rather than once per predicted image.
            let mut cache: Option<TagPostprocessCache> = None;
            for (out_idx, _media_id, res) in results {
                match res {
                    Ok(raw_tags) => {
                        if cache.is_none() && !raw_tags.is_empty() {
                            cache = Some(TagPostprocessCache::load(&pool).await);
                        }
                        let final_tags = match &cache {
                            Some(c) => c.apply(
                                raw_tags,
                                &params.blacklisted_tags,
                                &params.blacklisted_categories,
                            ),
                            None => Vec::new(),
                        };
                        out[out_idx] = BatchedPredictOutcome::Ok(final_tags, model.clone());
                    }
                    Err(detail) => {
                        out[out_idx] = BatchedPredictOutcome::Err(PredictError::Http(500, detail));
                    }
                }
            }
        }
        Ok(Err(failures)) => {
            for (out_idx, _media_id, detail) in failures {
                out[out_idx] = BatchedPredictOutcome::Err(PredictError::Http(500, detail));
            }
        }
        Err(e) => {
            for (out_idx, _media_id) in eligible_for_err {
                out[out_idx] = BatchedPredictOutcome::Err(PredictError::Http(
                    500,
                    format!("Error predicting tags: {e}"),
                ));
            }
        }
    }
    out
}

/// Sequential background job runner (one job at a time, FIFO by channel order).
pub async fn run_job(state: Arc<crate::AppState>, job_id: &str) {
    let jobs_dir = state.settings.read().await.ai_tagger_jobs_dir();
    let Some(meta) = read_job_meta(&jobs_dir, job_id) else {
        return;
    };
    if meta.get("status").and_then(Value::as_str) != Some("queued") {
        return;
    }
    let cancel = job_cancel_flag(job_id);
    let now = utc_now_iso();
    update_job_meta(&jobs_dir, job_id, |obj| {
        obj.insert("status".into(), json!("running"));
        if obj.get("started_at").map(|v| v.is_null()).unwrap_or(true) {
            obj.insert("started_at".into(), json!(now.clone()));
        }
    });

    let snap = meta
        .get("settings_snapshot")
        .cloned()
        .unwrap_or_else(|| json!({}));
    let media_ids: Vec<i32> = serde_json::from_str::<Value>(
        &std::fs::read_to_string(jobs_dir.join(job_id).join("media_ids.json")).unwrap_or_default(),
    )
    .ok()
    .and_then(|v| v.as_array().cloned())
    .unwrap_or_default()
    .iter()
    .filter_map(Value::as_i64)
    .map(|n| n as i32)
    .collect();

    let params = PredictOneParams {
        general_threshold: snap
            .get("general_threshold")
            .and_then(Value::as_f64)
            .unwrap_or(0.35),
        character_threshold: snap
            .get("character_threshold")
            .and_then(Value::as_f64)
            .unwrap_or(0.85),
        hide_rating_tags: snap
            .get("hide_rating_tags")
            .and_then(Value::as_bool)
            .unwrap_or(true),
        character_tags_first: snap
            .get("character_tags_first")
            .and_then(Value::as_bool)
            .unwrap_or(true),
        model_name: snap
            .get("model_name")
            .and_then(Value::as_str)
            .unwrap_or(DEFAULT_MODEL_NAME)
            .to_string(),
        blacklisted_tags: snap
            .get("blacklisted_tags")
            .and_then(Value::as_array)
            .map(|a| {
                a.iter()
                    .filter_map(Value::as_str)
                    .map(|s| s.to_string())
                    .collect()
            })
            .unwrap_or_default(),
        blacklisted_categories: snap
            .get("blacklisted_categories")
            .and_then(Value::as_array)
            .map(|a| {
                a.iter()
                    .filter_map(Value::as_str)
                    .map(|s| s.to_string())
                    .collect()
            })
            .unwrap_or_default(),
        frame_checkpoint: None,
        on_frame_progress: None,
        on_frame_checkpoint: None,
    };

    let pool_opt = state.pool.read().await.clone();
    let checkpoints_dir = job_checkpoints_dir(&jobs_dir, job_id);
    let snap_external = snap
        .get("external_enabled")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    // Resume state is loaded once and kept in memory: the old loop re-read and
    // re-parsed the whole results.jsonl before every chunk and after every
    // item (O(n^2)), and rewrote meta.json twice per item.
    let mut results_map: HashMap<i32, Value> = read_results_map(&jobs_dir, job_id);
    let mut last_meta_write = std::time::Instant::now()
        .checked_sub(std::time::Duration::from_secs(10))
        .unwrap_or_else(std::time::Instant::now);
    let mut stopped = false;
    let mut idx = 0usize;
    while idx < media_ids.len() {
        if cancel.load(Ordering::SeqCst) {
            stopped = true;
            break;
        }
        // Gather the next chunk of pending media ids, skipping any that
        // already have a persisted result (resume).
        let mut chunk: Vec<i32> = Vec::new();
        while idx < media_ids.len() && chunk.len() < STILL_JOB_CHUNK {
            let media_id = media_ids[idx];
            idx += 1;
            if results_map.contains_key(&media_id) {
                continue;
            }
            chunk.push(media_id);
        }
        if chunk.is_empty() {
            continue;
        }
        // Batch the per-item lookups: one media query and one tag query per
        // chunk instead of two round trips per item.
        let (basics, tags_map) = match pool_opt.as_ref() {
            Some(pool) => (
                fetch_media_basics(pool, &chunk).await,
                crate::api::fetch_media_tags(pool, &chunk).await,
            ),
            None => (HashMap::new(), HashMap::new()),
        };
        let outcomes = predict_stills_batch(&state, &chunk, &params).await;
        let mut chunk_records: Vec<(i32, Value)> = Vec::with_capacity(chunk.len());
        for (media_id, outcome) in chunk.iter().zip(outcomes.into_iter()) {
            // Existing tag names for has_new_tags.
            let mut existing_lower: HashSet<String> = HashSet::new();
            let mut filename = String::new();
            if let Some(b) = basics.get(media_id) {
                filename = b.filename.clone();
            }
            if let Some(tags) = tags_map.get(media_id) {
                for t in tags {
                    existing_lower.insert(t.row.name.to_lowercase());
                }
            }
            if last_meta_write.elapsed() >= std::time::Duration::from_millis(750) {
                update_job_meta(&jobs_dir, job_id, |obj| {
                    obj.insert("current_media_id".into(), json!(*media_id));
                    obj.insert("current_filename".into(), json!(filename.clone()));
                });
                last_meta_write = std::time::Instant::now();
            }
            let pred_result: Result<(Vec<PredictedTag>, String), PredictError> = match outcome {
                BatchedPredictOutcome::Ok(tags, used) => Ok((tags, used)),
                BatchedPredictOutcome::Err(e) => Err(e),
                BatchedPredictOutcome::Fallback => {
                    // Frame checkpoint resume (upstream `_load_frame_checkpoint`):
                    // a previous interrupted run may have partial per-frame
                    // scores/tags for this media; the pipeline only computes
                    // the remaining frames.
                    let mut media_params = params.clone();
                    media_params.frame_checkpoint = load_frame_checkpoint_for_mode(
                        &checkpoints_dir,
                        *media_id,
                        snap_external,
                    )
                    .map(Arc::new);
                    {
                        let jd = jobs_dir.clone();
                        let jid = job_id.to_string();
                        let fname = filename.clone();
                        let mid = *media_id;
                        media_params.on_frame_progress =
                            Some(Arc::new(move |done: i64, total: i64| {
                                update_job_meta(&jd, &jid, |obj| {
                                    obj.insert("current_media_id".into(), json!(mid));
                                    obj.insert("current_filename".into(), json!(fname.clone()));
                                    obj.insert("frames_done".into(), json!(done));
                                    obj.insert("frames_total".into(), json!(total));
                                });
                            }));
                    }
                    {
                        let ckpt_dir = checkpoints_dir.clone();
                        let mid = *media_id;
                        media_params.on_frame_checkpoint = Some(Arc::new(
                            move |ckpt: FrameCheckpoint| match ckpt {
                                FrameCheckpoint::Local { timestamps, scores } => {
                                    save_local_frame_checkpoint(
                                        &ckpt_dir, mid, &timestamps, &scores,
                                    );
                                    // A local run supersedes any stale external checkpoint.
                                    let _ = std::fs::remove_file(
                                        ckpt_dir.join(format!("{mid}.json")),
                                    );
                                }
                                FrameCheckpoint::External(ec) => {
                                    save_external_frame_checkpoint(
                                        &ckpt_dir,
                                        mid,
                                        &ec.timestamps,
                                        &ec.frame_tags,
                                    );
                                }
                            },
                        ));
                    }
                    // Snapshot external settings may be stale; predict_media reads live external config.
                    predict_media(&state, *media_id, &media_params, None).await
                }
            };
            match pred_result {
                Ok((tags, _used)) => {
                    let names: Vec<String> = tags.iter().map(|t| t.name.replace(' ', "_")).collect();
                    let has_new = names
                        .iter()
                        .any(|n| !existing_lower.contains(&n.to_lowercase()));
                    let rec = json!({"media_id": media_id, "status": "ok", "tags": names, "has_new_tags": has_new});
                    chunk_records.push((*media_id, rec));
                    delete_frame_checkpoint(&checkpoints_dir, *media_id);
                }
                Err(PredictError::Http(_, detail)) => {
                    let rec = json!({"media_id": media_id, "status": "error", "error": detail});
                    chunk_records.push((*media_id, rec));
                    delete_frame_checkpoint(&checkpoints_dir, *media_id);
                }
            }
        }
        // One append per chunk (instead of one file open per item); the
        // in-memory map only absorbs records that reached disk, so resume
        // semantics are unchanged.
        let mut text = String::new();
        for (_, rec) in &chunk_records {
            if let Ok(line) = serde_json::to_string(rec) {
                text.push_str(&line);
                text.push('\n');
            }
        }
        if !text.is_empty() {
            let path = jobs_dir.join(job_id).join("results.jsonl");
            match std::fs::OpenOptions::new().create(true).append(true).open(&path) {
                Ok(mut f) => match f.write_all(text.as_bytes()) {
                    Ok(()) => {
                        for (mid, rec) in chunk_records {
                            results_map.insert(mid, rec);
                        }
                    }
                    Err(e) => tracing::error!("ai tagger job result append failed: {e}"),
                },
                Err(e) => tracing::error!("ai tagger job result append failed: {e}"),
            }
        }
        let (processed, tagged, skipped, failed, has_pred) = job_counts(&results_map);
        update_job_meta(&jobs_dir, job_id, |obj| {
            obj.insert("processed".into(), json!(processed));
            obj.insert("tagged".into(), json!(tagged));
            obj.insert("skipped".into(), json!(skipped));
            obj.insert("failed".into(), json!(failed));
            obj.insert("has_predictions".into(), json!(has_pred));
            obj.insert("frames_done".into(), json!(0));
            obj.insert("frames_total".into(), json!(0));
        });
    }

    let (processed, tagged, skipped, failed, has_pred) = job_counts(&results_map);
    let now = utc_now_iso();
    if stopped {
        update_job_meta(&jobs_dir, job_id, |obj| {
            obj.insert("status".into(), json!("cancelled"));
            obj.insert("finished_at".into(), json!(now.clone()));
            obj.insert("processed".into(), json!(processed));
            obj.insert("tagged".into(), json!(tagged));
            obj.insert("skipped".into(), json!(skipped));
            obj.insert("failed".into(), json!(failed));
            obj.insert("has_predictions".into(), json!(has_pred));
            obj.insert("current_media_id".into(), Value::Null);
            obj.insert("current_filename".into(), Value::Null);
            obj.insert("frames_done".into(), json!(0));
            obj.insert("frames_total".into(), json!(0));
        });
    } else {
        update_job_meta(&jobs_dir, job_id, |obj| {
            obj.insert("status".into(), json!("completed"));
            obj.insert("finished_at".into(), json!(now.clone()));
            obj.insert("processed".into(), json!(processed));
            obj.insert("tagged".into(), json!(tagged));
            obj.insert("skipped".into(), json!(skipped));
            obj.insert("failed".into(), json!(failed));
            obj.insert("has_predictions".into(), json!(has_pred));
            obj.insert("current_media_id".into(), Value::Null);
            obj.insert("current_filename".into(), Value::Null);
            obj.insert("frames_done".into(), json!(0));
            obj.insert("frames_total".into(), json!(0));
        });
    }
    cancel_registry().lock().unwrap().remove(job_id);
}

/// Settings snapshot stored in job meta.json (mirrors upstream; no api_key).
#[allow(clippy::too_many_arguments)]
pub fn build_settings_snapshot(
    wd: &Value,
    model_name: &str,
    general_threshold: f64,
    character_threshold: f64,
    hide_rating_tags: bool,
    character_tags_first: bool,
    dedup_max_distance: i64,
) -> Value {
    let ext = wd.get("external").cloned().unwrap_or_else(|| json!({}));
    let mf = multi_frame_settings(wd, dedup_max_distance);
    let base_mf = json!({
        "enabled": mf.enabled,
        "max_frames": mf.max_frames,
        "consistency_percent": mf.consistency_percent,
        "dedup_max_distance": mf.dedup_max_distance,
    });
    let blacklisted_tags = wd
        .get("blacklisted_tags")
        .cloned()
        .unwrap_or_else(|| json!([]));
    let blacklisted_categories = wd
        .get("blacklisted_categories")
        .cloned()
        .unwrap_or_else(|| json!([]));
    if ext.get("enabled").and_then(Value::as_bool).unwrap_or(false) {
        let provider = ext_str(&ext, "provider", PROVIDER_BLOMBOORU_TAGGER).to_string();
        let ext_model = if provider == PROVIDER_BLOMBOORU_TAGGER {
            let m = model_name.trim().to_string();
            if m.is_empty() {
                ext_str(&ext, "model_name", "").trim().to_string()
            } else {
                m
            }
        } else {
            String::new()
        };
        let inf_cfg = if provider == PROVIDER_BLOMBOORU_TAGGER {
            resolve_external_inference_config(&ext, &ext_model)
        } else {
            None
        };
        return json!({
            "external_enabled": true,
            "external_provider": provider,
            "external_url": ext_str(&ext, "url", ""),
            "external_auth_header": ext_str(&ext, "auth_header", "Authorization"),
            "external_auth_prefix": ext.get("auth_prefix").and_then(Value::as_str).unwrap_or("Bearer"),
            "external_request_format": ext_str(&ext, "request_format", "multipart"),
            "external_image_field": ext_str(&ext, "image_field", "file"),
            "external_base64_data_uri": ext.get("base64_data_uri").and_then(Value::as_bool).unwrap_or(false),
            "external_timeout_seconds": ext.get("timeout_seconds").and_then(Value::as_i64).unwrap_or(60),
            "fallback_to_local": ext.get("fallback_to_local").and_then(Value::as_bool).unwrap_or(false),
            "local_fallback_model_name": wd.get("model_name").and_then(Value::as_str).unwrap_or(DEFAULT_MODEL_NAME),
            "model_name": if ext_model.is_empty() { provider.clone() } else { ext_model.clone() },
            "model_display_name": if ext_model.is_empty() { provider.clone() } else { ext_model.clone() },
            "general_threshold": general_threshold,
            "character_threshold": character_threshold,
            "hide_rating_tags": hide_rating_tags,
            "character_tags_first": character_tags_first,
            "blacklisted_tags": blacklisted_tags,
            "blacklisted_categories": blacklisted_categories,
            "inference_config": inf_cfg,
            "multi_frame": base_mf,
        });
    }
    json!({
        "external_enabled": false,
        "model_name": model_name,
        "model_display_name": model_name,
        "general_threshold": general_threshold,
        "character_threshold": character_threshold,
        "hide_rating_tags": hide_rating_tags,
        "character_tags_first": character_tags_first,
        "blacklisted_tags": blacklisted_tags,
        "blacklisted_categories": blacklisted_categories,
        "inference_config": Value::Null,
        "multi_frame": base_mf,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn cfg() -> ModelInferenceConfig {
        ModelInferenceConfig::default()
    }

    #[test]
    fn clamp_threshold_bounds() {
        assert_eq!(clamp_threshold(Some(&json!(0.5)), 0.35), 0.5);
        assert_eq!(clamp_threshold(Some(&json!(2.0)), 0.35), 1.0);
        assert_eq!(clamp_threshold(Some(&json!(-1.0)), 0.35), 0.0);
        assert_eq!(clamp_threshold(None, 0.35), 0.35);
        assert_eq!(clamp_threshold(Some(&json!("x")), 0.85), 0.85);
    }

    #[test]
    fn clamp_model_config_enums_and_ranges() {
        let base = cfg();
        let raw = json!({
            "batch_size": 999, "temperature": 0.0, "input_size": 10,
            "input_layout": "bogus", "color_space": "RGB", "resize_mode": "stretch",
            "interpolation": "lanczos", "normalization": "custom",
            "norm_mean": [1.0, 2.0], "norm_std": [0.001, 0.0, 99.0],
            "output_activation": "auto", "output_index": 99
        });
        let c = clamp_model_config(Some(&raw), Some(&base));
        assert_eq!(c.batch_size, 64);
        assert_eq!(c.temperature, 0.05);
        assert_eq!(c.input_size, 64);
        assert_eq!(c.input_layout, "nhwc");
        assert_eq!(c.color_space, "rgb");
        assert_eq!(c.resize_mode, "stretch");
        assert_eq!(c.norm_mean, [0.5, 0.5, 0.5]);
        assert_eq!(c.norm_std[0], 0.001);
        assert_eq!(c.norm_std[2], 10.0);
        assert_eq!(c.output_index, 15);
    }

    #[test]
    fn device_pref_parse() {
        // Env is process-global; only check mapping logic via values we control
        // in a child-safe way: current env may be unset in tests.
        if std::env::var("BLOMBOORU_WD_TAGGER_DEVICE").is_err() {
            assert_eq!(device_pref(), DevicePref::Auto);
        }
    }

    #[test]
    fn normalize_category_ids_and_names() {
        assert_eq!(normalize_category_name(Some(&json!(0))), "general");
        assert_eq!(normalize_category_name(Some(&json!(4))), "character");
        assert_eq!(normalize_category_name(Some(&json!(9))), "rating");
        assert_eq!(normalize_category_name(Some(&json!("series"))), "copyright");
        assert_eq!(normalize_category_name(Some(&json!("style"))), "artist");
        assert_eq!(normalize_category_name(None), "general");
    }

    #[test]
    fn label_csv_parsing() {
        let dir = std::env::temp_dir().join(format!("blom-labels-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let p = dir.join("selected_tags.csv");
        std::fs::write(&p, "name,category\n\"1girl, solo\",0\nblue_hair,4\n").unwrap();
        let td = parse_label_data(&p).unwrap();
        assert_eq!(
            td.names,
            vec!["1girl, solo".to_string(), "blue_hair".to_string()]
        );
        assert_eq!(td.categories[1], "character");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn label_pixai_json_parsing() {
        let dir = std::env::temp_dir().join(format!("blom-labels2-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let p = dir.join("tags.json");
        std::fs::write(
            &p,
            r#"{"num_classes":3,"categories":[{"name":"general","offset":0,"count":2,"tags":["a","b"]},{"name":"character","offset":2,"count":1,"tags":["hatsune_miku"]}]}"#,
        )
        .unwrap();
        let td = parse_label_data(&p).unwrap();
        assert!(td.is_pixai);
        assert_eq!(td.names[2], "hatsune_miku");
        assert_eq!(td.categories[2], "character");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn extract_tags_thresholds_and_rating() {
        let td = TagData {
            names: vec![
                "1girl".into(),
                "hatsune_miku".into(),
                "rating:safe".into(),
                "blue_hair".into(),
            ],
            categories: vec![
                "general".into(),
                "character".into(),
                "rating".into(),
                "general".into(),
            ],
            is_pixai: false,
            label_format: "csv".into(),
        };
        let scores = vec![0.9f32, 0.9, 0.8, 0.2];
        let tags = extract_tags_from_scores(&td, &scores, 0.35, 0.85, true, true);
        assert_eq!(tags.len(), 2);
        assert_eq!(tags[0].name, "hatsune_miku");
        let tags2 = extract_tags_from_scores(&td, &scores, 0.35, 0.85, false, false);
        assert_eq!(tags2.len(), 3);
        assert!(tags2.iter().any(|t| t.category == "rating"));
    }

    #[test]
    fn aggregate_multiframe_consistency() {
        let td = TagData {
            names: vec!["a".into(), "b".into(), "c".into()],
            categories: vec!["general".into(), "general".into(), "character".into()],
            is_pixai: false,
            label_format: "csv".into(),
        };
        // 4 frames; 'a' passes in 1 (needs ceil(0.3*4)=2) -> dropped.
        // 'b' passes in 3 -> kept with mean over passing. 'c' character passes in 1 -> kept.
        let scores = vec![
            vec![0.9f32, 0.8, 0.0],
            vec![0.1, 0.7, 0.95],
            vec![0.1, 0.6, 0.0],
            vec![0.1, 0.1, 0.0],
        ];
        let tags = aggregate_frame_scores(&td, &scores, 0.35, 0.85, 0.3, true, false);
        let names: Vec<&str> = tags.iter().map(|t| t.name.as_str()).collect();
        assert!(names.contains(&"b"), "{names:?}");
        assert!(names.contains(&"c"), "{names:?}");
        assert!(!names.contains(&"a"), "{names:?}");
    }

    #[test]
    fn output_postprocessing_auto_and_temperature() {
        let (probs, resolved) = apply_output_postprocessing(&[2.0, -2.0], "auto", 1.0);
        assert_eq!(resolved, "sigmoid");
        assert!(probs[0] > 0.8 && probs[1] < 0.2);
        let (probs2, resolved2) = apply_output_postprocessing(&[0.5, 0.9], "auto", 1.0);
        assert_eq!(resolved2, "none");
        assert_eq!(probs2, vec![0.5, 0.9]);
    }

    #[test]
    fn blacklist_wildcards() {
        let tags = vec![
            PredictedTag::new("blue_hair", "general", 0.9),
            PredictedTag::new("hatsune_miku", "character", 0.9),
        ];
        let out = filter_tags_blacklist(tags, &["blue_*".into()], &["character".into()]);
        assert!(out.is_empty());
        let tags2 = vec![PredictedTag::new("blue_hair", "general", 0.9)];
        let out2 = filter_tags_blacklist(tags2, &["red_*".into()], &[]);
        assert_eq!(out2.len(), 1);
    }

    #[test]
    fn prepare_image_shapes_and_bgr() {
        let img = image::DynamicImage::ImageRgb8(image::RgbImage::from_pixel(
            4,
            2,
            image::Rgb([10u8, 20, 30]),
        ));
        let mut c = cfg();
        c.input_size = 8;
        let (vals, dims) = prepare_image(&img, &c, false);
        assert_eq!(dims, vec![8, 8, 3]);
        assert_eq!(vals.len(), 8 * 8 * 3);
        // BGR swap on first pixel (white padding corners stay 255).
        assert_eq!(vals[0], 255.0);
        // imagenet normalization path runs
        c.normalization = "imagenet".into();
        c.color_space = "rgb".into();
        let (v2, d2) = prepare_image(&img, &c, false);
        assert_eq!(d2, vec![8, 8, 3]);
        assert!(v2.iter().all(|x| x.is_finite()));
        // nchw
        c.input_layout = "nchw".into();
        let (_v3, d3) = prepare_image(&img, &c, true);
        assert_eq!(d3, vec![3, 8, 8]);
    }

    #[test]
    fn external_url_validation() {
        assert!(validate_external_url("http://127.0.0.1:8000").is_ok());
        assert!(validate_external_url("https://tagger.example.com/v1").is_ok());
        assert!(validate_external_url("").is_err());
        assert!(validate_external_url("ftp://x").is_err());
        assert!(validate_external_url("http://169.254.169.254").is_err());
        assert!(validate_external_url("http://metadata.google.internal").is_err());
    }

    #[test]
    fn external_merge_masks_key() {
        let existing = json!({"provider": "generic", "api_key": "secret1"});
        let merged = merge_external_settings(&existing, &json!({"api_key": "***"})).unwrap();
        assert_eq!(merged["api_key"], json!("secret1"));
        let masked = mask_external_settings(&merged);
        assert_eq!(masked["api_key"], json!("***"));
        assert_eq!(masked["has_api_key"], json!(true));
        assert!(merge_external_settings(&existing, &json!({"provider": "bogus"})).is_err());
    }

    #[test]
    fn parse_external_shapes() {
        let (items, has, fmt) = parse_external_response(
            &json!({"tags": [{"name": "a b", "confidence": 0.9, "category": "general"}]}),
        )
        .unwrap();
        assert_eq!(fmt, "object_list");
        assert!(has);
        assert_eq!(items[0].name, "a_b");
        let (items2, has2, fmt2) =
            parse_external_response(&json!({"general": {"blue_hair": 0.8}})).unwrap();
        assert_eq!(fmt2, "categorized_scores");
        assert!(has2);
        assert_eq!(items2[0].category.as_deref(), Some("general"));
        let (items3, _h3, _f3) = parse_external_response(&json!(["solo", "1girl"])).unwrap();
        assert_eq!(items3.len(), 2);
    }

    #[test]
    fn target_frame_count_curve() {
        assert_eq!(target_frame_count(None, 12), 1);
        assert_eq!(target_frame_count(Some(5.0), 12), 4);
        assert_eq!(target_frame_count(Some(60.0), 12), 8);
        assert_eq!(target_frame_count(Some(3600.0), 12), 12);
    }

    #[test]
    fn slugify_basic() {
        assert_eq!(slugify("My Cool Model!"), "my-cool-model");
        assert_eq!(slugify("---"), "model");
    }

    #[test]
    fn adaptive_batch_size_progression() {
        // No OOM yet: double up to max.
        assert_eq!(next_adaptive_batch_size(1, 8, false, false), 2);
        assert_eq!(next_adaptive_batch_size(2, 8, false, false), 4);
        assert_eq!(next_adaptive_batch_size(4, 8, false, false), 8);
        assert_eq!(next_adaptive_batch_size(8, 8, false, false), 8);
        // After OOM: grow cautiously by 1 (upstream next_batch_size).
        assert_eq!(next_adaptive_batch_size(1, 8, true, false), 2);
        assert_eq!(next_adaptive_batch_size(4, 8, true, false), 5);
        assert_eq!(next_adaptive_batch_size(8, 8, true, false), 8);
        // Fixed-batch-one and max<=1 always stay at 1.
        assert_eq!(next_adaptive_batch_size(4, 8, false, true), 1);
        assert_eq!(next_adaptive_batch_size(4, 1, false, false), 1);
        assert_eq!(oom_retry_batch_size(8), 4);
        assert_eq!(oom_retry_batch_size(3), 1);
        assert_eq!(oom_retry_batch_size(1), 1);
    }

    #[test]
    fn ort_thread_and_idle_parsing() {
        assert_eq!(ort_intra_threads(32, None), 8);
        assert_eq!(ort_intra_threads(4, None), 4);
        assert_eq!(ort_intra_threads(4, Some("3")), 3);
        assert_eq!(ort_intra_threads(4, Some("999")), 64);
        assert_eq!(ort_intra_threads(4, Some("0")), 4);
        assert_eq!(ort_intra_threads(4, Some("bogus")), 4);
        assert_eq!(idle_timeout_secs(None), 60);
        assert_eq!(idle_timeout_secs(Some("0")), 0);
        assert_eq!(idle_timeout_secs(Some("120")), 120);
        assert_eq!(idle_timeout_secs(Some("bogus")), 60);
    }

    #[test]
    fn checkpoint_remaining_timestamps_logic() {
        let sampled = vec![0.5, 1.5, 2.5];
        assert_eq!(
            checkpoint_remaining_timestamps(&sampled, &sampled, 1),
            Some(vec![1.5, 2.5])
        );
        assert_eq!(
            checkpoint_remaining_timestamps(&sampled, &sampled, 3),
            Some(vec![])
        );
        // Mismatched timestamps or overflow -> checkpoint ignored.
        assert_eq!(
            checkpoint_remaining_timestamps(&sampled, &[0.5, 9.9, 2.5], 1),
            None
        );
        assert_eq!(checkpoint_remaining_timestamps(&sampled, &sampled, 4), None);
        assert_eq!(checkpoint_remaining_timestamps(&sampled, &[0.5], 1), None);
    }

    #[test]
    fn local_checkpoint_npz_roundtrip() {
        let dir = std::env::temp_dir().join(format!("blom-ckpt-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let timestamps = vec![0.5, 1.5, 2.5];
        let scores = vec![vec![0.1f32, 0.9], vec![0.8, 0.2]];
        save_local_frame_checkpoint(&dir, 42, &timestamps, &scores);
        let loaded = load_local_frame_checkpoint(&dir, 42).expect("checkpoint loads");
        assert_eq!(loaded.0, timestamps);
        assert_eq!(loaded.1, scores);
        // Mode routing + deletion.
        let ckpt = load_frame_checkpoint_for_mode(&dir, 42, false).unwrap();
        assert!(matches!(ckpt, FrameCheckpoint::Local { .. }));
        assert!(load_frame_checkpoint_for_mode(&dir, 42, true).is_none());
        delete_frame_checkpoint(&dir, 42);
        assert!(load_local_frame_checkpoint(&dir, 42).is_none());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn external_checkpoint_json_roundtrip() {
        let dir = std::env::temp_dir().join(format!("blom-ckpt2-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let timestamps = vec![0.25, 0.75];
        let frame_tags = vec![vec![PredictedTag::new("blue_hair", "general", 0.9)], vec![]];
        save_external_frame_checkpoint(&dir, 7, &timestamps, &frame_tags);
        let loaded = load_external_frame_checkpoint(&dir, 7).expect("external loads");
        assert_eq!(loaded.timestamps, timestamps);
        assert_eq!(loaded.frame_tags.len(), 2);
        assert_eq!(loaded.frame_tags[0][0].name, "blue_hair");
        assert!((loaded.frame_tags[0][0].confidence - 0.9).abs() < 1e-9);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn hf_tree_parsing_and_blob_names() {
        let v = json!([
            {"path": "model.onnx", "size": 100, "lfs": {"size": 100, "sha256": "AABB"}},
            {"path": "selected_tags.csv", "size": 10},
            {"path": "model.onnx.data", "size": 5, "lfs": {"size": 5, "sha256": "0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef"}}
        ]);
        let m = parse_hf_tree_entries(&v);
        assert_eq!(m["model.onnx"].size, Some(100));
        // Short/invalid hashes are rejected.
        assert_eq!(m["model.onnx"].sha256, None);
        assert_eq!(m["selected_tags.csv"].sha256, None);
        assert_eq!(
            m["model.onnx.data"].sha256.as_deref(),
            Some("0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef")
        );
        assert_eq!(
            blob_name_for(
                Some("0123456789ABCDEF0123456789ABCDEF0123456789ABCDEF0123456789ABCDEF"),
                Some("etag")
            ),
            "0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef"
        );
        assert_eq!(blob_name_for(None, Some("\"abc-123\"")), "abc-123");
        assert_eq!(blob_name_for(None, Some("../evil")), "evil");
        assert_eq!(blob_name_for(None, None).len(), 64);
    }

    #[test]
    fn downloaded_file_verification() {
        let dir = std::env::temp_dir().join(format!("blom-hfverify-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let p = dir.join("model.onnx");
        std::fs::write(&p, b"hello world").unwrap();
        let sha = sha256_file(&p).unwrap();
        let good = HfFileMeta {
            size: Some(11),
            sha256: Some(sha.clone()),
        };
        assert!(check_downloaded_file(&p, Some(&good), None).is_ok());
        // Etag-derived hash fallback when metadata has no hash.
        assert!(check_downloaded_file(&p, None, Some(&sha)).is_ok());
        // Size mismatch.
        let bad_size = HfFileMeta {
            size: Some(12),
            sha256: None,
        };
        assert!(check_downloaded_file(&p, Some(&bad_size), None).is_err());
        // Hash mismatch.
        let bad_sha = HfFileMeta {
            size: Some(11),
            sha256: Some("0".repeat(64)),
        };
        assert!(check_downloaded_file(&p, Some(&bad_sha), None).is_err());
        // Empty file never verifies.
        let empty = dir.join("empty.onnx");
        std::fs::write(&empty, b"").unwrap();
        assert!(check_downloaded_file(&empty, None, None).is_err());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn strict_model_downloaded_layouts() {
        let root = std::env::temp_dir().join(format!("blom-models-{}", std::process::id()));
        let models_dir = root.join("models");
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(&models_dir).unwrap();
        let ctx = TaggerCtx {
            models_dir: models_dir.clone(),
            custom_models_dir: root.join("custom_models"),
            data_dir: root.clone(),
        };
        // Bare files at the models root must NOT count for any model.
        std::fs::write(models_dir.join("model.onnx"), b"x").unwrap();
        std::fs::write(models_dir.join("selected_tags.csv"), b"x").unwrap();
        assert!(!is_model_downloaded(&ctx, "wd-eva02-large-tagger-v3"));
        assert!(!is_model_downloaded(&ctx, "wd-vit-tagger-v3"));
        // Partial HF layout (model only) is not downloaded.
        let snap = models_dir
            .join("models--SmilingWolf--wd-eva02-large-tagger-v3")
            .join("snapshots")
            .join("abc123");
        std::fs::create_dir_all(&snap).unwrap();
        std::fs::write(snap.join("model.onnx"), b"weights").unwrap();
        assert!(!is_model_downloaded(&ctx, "wd-eva02-large-tagger-v3"));
        // Complete HF layout counts.
        std::fs::write(snap.join("selected_tags.csv"), b"name,category\na,0\n").unwrap();
        assert!(is_model_downloaded(&ctx, "wd-eva02-large-tagger-v3"));
        // Other models still not downloaded (no cross-model leakage).
        assert!(!is_model_downloaded(&ctx, "wd-vit-tagger-v3"));
        // Empty files do not count.
        let snap2 = models_dir
            .join("models--SmilingWolf--wd-vit-tagger-v3")
            .join("snapshots")
            .join("def456");
        std::fs::create_dir_all(&snap2).unwrap();
        std::fs::write(snap2.join("model.onnx"), b"").unwrap();
        std::fs::write(snap2.join("selected_tags.csv"), b"x").unwrap();
        assert!(!is_model_downloaded(&ctx, "wd-vit-tagger-v3"));
        // Repo-scoped direct layout counts.
        let direct = models_dir.join("SmilingWolf--wd-vit-tagger-v3");
        std::fs::create_dir_all(&direct).unwrap();
        std::fs::write(direct.join("model.onnx"), b"weights").unwrap();
        std::fs::write(direct.join("selected_tags.csv"), b"x").unwrap();
        assert!(is_model_downloaded(&ctx, "wd-vit-tagger-v3"));
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn job_create_writes_promoted_checkpoints() {
        let root = std::env::temp_dir().join(format!("blom-jobckpt-{}", std::process::id()));
        let jobs_dir = root.join("jobs");
        let _ = std::fs::remove_dir_all(&root);
        let mut local: HashMap<i32, (Vec<f64>, Vec<Vec<f32>>)> = HashMap::new();
        local.insert(5, (vec![0.5, 1.5], vec![vec![0.9f32]]));
        let mut external: HashMap<i32, (Vec<f64>, Vec<Vec<PredictedTag>>)> = HashMap::new();
        external.insert(
            6,
            (
                vec![0.5, 1.5],
                vec![vec![PredictedTag::new("a", "general", 0.8)]],
            ),
        );
        let meta = create_job_files(
            &jobs_dir,
            &[5, 6, 7],
            json!({"model_name": "wd-eva02-large-tagger-v3"}),
            None,
            Some(&local),
            Some(&external),
        )
        .unwrap();
        let job_id = meta.get("id").and_then(Value::as_str).unwrap().to_string();
        let ckpt_dir = job_checkpoints_dir(&jobs_dir, &job_id);
        assert!(load_local_frame_checkpoint(&ckpt_dir, 5).is_some());
        assert!(load_external_frame_checkpoint(&ckpt_dir, 6).is_some());
        assert!(load_local_frame_checkpoint(&ckpt_dir, 7).is_none());
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn stream_checkpoints_snapshot_excludes_completed() {
        let sid = register_foreground_stream(&[1, 2], json!({}));
        stream_update_local_checkpoint(&sid, 1, &[0.5, 1.5], &[vec![0.9f32]]);
        stream_update_external_checkpoint(
            &sid,
            2,
            &[0.5, 1.5],
            &[vec![PredictedTag::new("a", "general", 0.9)]],
        );
        stream_record_result(&sid, 1, &[PredictedTag::new("a", "general", 0.9)], true);
        let (_results, local, external) = stream_snapshot_for_promotion(&sid).unwrap();
        assert!(!local.contains_key(&1));
        assert!(external.contains_key(&2));
        unregister_foreground_stream(&sid);
    }

    // -----------------------------------------------------------------------
    // Property tests: historical invariants over generated inputs.
    // All strategies are bounded and configs use 32-64 cases so these stay
    // fast and never touch a model, the network, or a GPU.
    // -----------------------------------------------------------------------
    use proptest::prelude::*;

    fn prop_temp_dir(prefix: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "blom-prop-{}-{}-{}",
            prefix,
            std::process::id(),
            random_hex(8)
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    fn prop_text(alphabet: Vec<char>, max_len: usize) -> impl Strategy<Value = String> {
        prop::collection::vec(prop::sample::select(alphabet), 0..=max_len)
            .prop_map(|chars| chars.into_iter().collect())
    }

    fn prop_scaled(lo: i64, hi: i64, div: f64) -> impl Strategy<Value = f64> {
        (lo..=hi).prop_map(move |n| n as f64 / div)
    }

    fn prop_score_f64() -> impl Strategy<Value = f64> {
        prop_scaled(0, 1200, 1000.0)
    }

    fn prop_score_f32() -> impl Strategy<Value = f32> {
        (0i64..=1200).prop_map(|n| n as f32 / 1000.0)
    }

    fn prop_token(tokens: Vec<&'static str>) -> impl Strategy<Value = &'static str> {
        prop::sample::select(tokens)
    }

    fn prop_close(a: f64, b: f64) {
        assert!((a - b).abs() <= 1e-6, "{a} vs {b}");
    }

    fn prop_expected_category_code(n: i64) -> &'static str {
        match n {
            0 => "general",
            1 => "artist",
            3 => "copyright",
            4 => "character",
            5 => "meta",
            9 => "rating",
            _ => "general",
        }
    }

    fn prop_expected_category_string(raw: &str) -> &'static str {
        let t = raw.trim().to_lowercase();
        if !t.is_empty() && t.chars().all(|c| c.is_ascii_digit()) {
            if let Ok(n) = t.parse::<i64>() {
                return prop_expected_category_code(n);
            }
        }
        match t.as_str() {
            "general" | "gen" => "general",
            "character" | "char" | "characters" => "character",
            "copyright" | "series" | "ip" | "copyrights" => "copyright",
            "artist" | "style" | "creator" | "artists" => "artist",
            "meta" | "metadata" | "year" => "meta",
            "rating" | "ratings" => "rating",
            _ => "general",
        }
    }

    fn prop_expected_enum(token: &str, allowed: &[&str], default: &str) -> String {
        let lowered = token.trim().to_lowercase();
        if allowed.contains(&lowered.as_str()) {
            lowered
        } else if allowed.contains(&default) {
            default.to_string()
        } else {
            allowed[0].to_string()
        }
    }

    /// Independent recursive wildcard oracle ('*' = any run, '?' = one char,
    /// everything else literal, including '[' and '\\').
    fn prop_ref_wildcard_match(pattern: &str, text: &str) -> bool {
        fn rec(p: &[char], t: &[char]) -> bool {
            if p.is_empty() {
                return t.is_empty();
            }
            if p[0] == '*' {
                return rec(&p[1..], t) || (!t.is_empty() && rec(p, &t[1..]));
            }
            if t.is_empty() {
                return false;
            }
            (p[0] == '?' || p[0] == t[0]) && rec(&p[1..], &t[1..])
        }
        let p: Vec<char> = pattern.chars().collect();
        let t: Vec<char> = text.chars().collect();
        rec(&p, &t)
    }

    fn prop_tag_data(names: Vec<String>, cats: Vec<String>) -> TagData {
        TagData {
            names,
            categories: cats,
            is_pixai: false,
            label_format: "csv".into(),
        }
    }

    fn prop_assert_descending(tags: &[PredictedTag]) {
        for w in tags.windows(2) {
            assert!(
                w[0].confidence >= w[1].confidence - 1e-12,
                "not descending: {w:?}"
            );
        }
    }

    fn prop_assert_category_blocks(tags: &[PredictedTag], order: &[&str]) {
        let mut last_idx = 0usize;
        let mut last_conf = f64::INFINITY;
        for t in tags {
            let idx = order
                .iter()
                .position(|c| *c == t.category)
                .unwrap_or_else(|| panic!("unexpected category {}", t.category));
            assert!(idx >= last_idx, "category blocks out of order: {tags:?}");
            if idx == last_idx {
                assert!(t.confidence <= last_conf + 1e-12, "block not descending");
            }
            last_idx = idx;
            last_conf = t.confidence;
        }
    }

    proptest! {
        #![proptest_config(ProptestConfig::with_cases(48))]

        #[test]
        fn prop_clamp_threshold_bounds(
            raw_scaled in prop_scaled(-2000, 3000, 100.0),
            default_scaled in prop_scaled(-1000, 2000, 100.0),
            kind in 0..4usize,
        ) {
            let value = match kind {
                0 => json!(raw_scaled),
                1 => json!(true),
                2 => json!("0.5"),
                _ => Value::Null,
            };
            let got = clamp_threshold(Some(&value), default_scaled);
            assert!((0.0..=1.0).contains(&got), "got {got}");
            let expected = if kind == 0 {
                raw_scaled.clamp(0.0, 1.0)
            } else {
                default_scaled.clamp(0.0, 1.0)
            };
            prop_close(got, expected);
            // Missing value clamps the default itself.
            prop_close(
                clamp_threshold(None, default_scaled),
                default_scaled.clamp(0.0, 1.0),
            );
        }

        #[test]
        fn prop_clamp_model_config_ranges_and_enums(
            batch_int in -100i64..10000,
            batch_kind in 0..4usize,
            temp_scaled in prop_scaled(-500, 2000, 100.0),
            temp_kind in 0..3usize,
            input_size in -100i64..5000,
            output_index in -20i64..100,
            layout_tok in prop_token(vec!["nhwc", " NCHW ", "auto", "AUTO", "bogus", "", "nhw"]),
            color_tok in prop_token(vec!["bgr", "RGB", "rgb", "cmyk", ""]),
            resize_tok in prop_token(vec!["pad_white", "PAD_BLACK", "stretch", "squash", ""]),
            interp_tok in prop_token(vec!["bicubic", "Bilinear", "lanczos", "cubic", ""]),
            norm_tok in prop_token(vec!["none_255", "ZERO_TO_ONE", "minus_one_to_one", "imagenet", "custom", "bogus"]),
            act_tok in prop_token(vec!["auto", "SIGMOID", "none", "relu", ""]),
            mean_vec in prop::collection::vec(prop_scaled(-2000, 2000, 100.0), 0..=4usize),
            std_vec in prop::collection::vec(prop_scaled(-100, 2000, 100.0), 0..=4usize),
        ) {
            let base = ModelInferenceConfig {
                batch_size: 7,
                temperature: 2.0,
                input_layout: "nchw".into(),
                color_space: "rgb".into(),
                resize_mode: "stretch".into(),
                interpolation: "lanczos".into(),
                normalization: "imagenet".into(),
                norm_mean: [0.1, 0.2, 0.3],
                norm_std: [1.0, 2.0, 3.0],
                output_activation: "sigmoid".into(),
                ..ModelInferenceConfig::default()
            };
            let batch_value = match batch_kind {
                0 => json!(batch_int),
                1 => json!(true),
                2 => json!("12"),
                _ => Value::Null,
            };
            let temp_value = match temp_kind {
                0 => json!(temp_scaled),
                1 => json!(false),
                _ => Value::Null,
            };
            let raw = json!({
                "batch_size": batch_value,
                "temperature": temp_value,
                "input_size": input_size,
                "input_layout": layout_tok,
                "color_space": color_tok,
                "resize_mode": resize_tok,
                "interpolation": interp_tok,
                "normalization": norm_tok,
                "norm_mean": mean_vec,
                "norm_std": std_vec,
                "output_activation": act_tok,
                "output_index": output_index,
            });
            let c = clamp_model_config(Some(&raw), Some(&base));
            assert!((1..=64).contains(&c.batch_size), "{c:?}");
            if batch_kind == 0 {
                assert_eq!(c.batch_size, batch_int.clamp(1, 64));
            } else {
                assert_eq!(c.batch_size, 7);
            }
            assert!((0.05..=5.0).contains(&c.temperature), "{c:?}");
            if temp_kind == 0 {
                prop_close(c.temperature, temp_scaled.clamp(0.05, 5.0));
            } else {
                prop_close(c.temperature, 2.0);
            }
            assert_eq!(c.input_size, input_size.clamp(64, 2048));
            assert_eq!(c.output_index, output_index.clamp(0, 15));
            assert_eq!(c.input_layout, prop_expected_enum(layout_tok, VALID_INPUT_LAYOUTS, "nchw"));
            assert_eq!(c.color_space, prop_expected_enum(color_tok, VALID_COLOR_SPACES, "rgb"));
            assert_eq!(c.resize_mode, prop_expected_enum(resize_tok, VALID_RESIZE_MODES, "stretch"));
            assert_eq!(c.interpolation, prop_expected_enum(interp_tok, VALID_INTERPOLATIONS, "lanczos"));
            assert_eq!(c.normalization, prop_expected_enum(norm_tok, VALID_NORMALIZATIONS, "imagenet"));
            assert_eq!(c.output_activation, prop_expected_enum(act_tok, VALID_OUTPUT_ACTIVATIONS, "sigmoid"));
            // Vector fields: exactly-3 arrays clamp elementwise, anything
            // else falls back to the (already in-range) base defaults.
            if mean_vec.len() == 3 {
                for (got, raw_v) in c.norm_mean.iter().zip(&mean_vec) {
                    prop_close(*got, raw_v.clamp(-10.0, 10.0));
                }
            } else {
                assert_eq!(c.norm_mean, [0.1, 0.2, 0.3]);
            }
            if std_vec.len() == 3 {
                for (got, raw_v) in c.norm_std.iter().zip(&std_vec) {
                    prop_close(*got, raw_v.clamp(0.001, 10.0));
                }
            } else {
                assert_eq!(c.norm_std, [1.0, 2.0, 3.0]);
            }
        }

        #[test]
        fn prop_normalize_category_codes_aliases_and_junk(
            code in -5i64..15,
            alias_tok in prop_token(vec![
                "general", " GeN ", "character", "CHAR", "characters", "copyright",
                "Series", "ip", "artist", "style", "creator", "meta", "metadata",
                "year", "rating", "RATINGS", "bogus", "", "0", "04", "9", "2",
                "99999999999999999999999999", "generalx",
            ]),
            value_kind in 0..6usize,
        ) {
            let (value, expected): (Value, &'static str) = match value_kind {
                0 => (json!(code), prop_expected_category_code(code)),
                1 => (json!(alias_tok), prop_expected_category_string(alias_tok)),
                2 => (json!(true), "general"),
                3 => (Value::Null, "general"),
                4 => (json!([code, "character"]), "general"),
                _ => (json!({"category": code}), "general"),
            };
            let got = normalize_category_name(Some(&value));
            assert_eq!(got, expected, "value={value}");
            assert!(["general", "artist", "copyright", "character", "meta", "rating"].contains(&got.as_str()));
            assert_eq!(normalize_category_name(None), "general");
        }

        #[test]
        fn prop_extract_tags_thresholds_and_ordering(
            cats in prop::collection::vec(
                prop_token(vec!["general", "character", "copyright", "artist", "meta", "rating", "bogus"]),
                0..=8usize,
            ),
            empty_mask in prop::collection::vec(any::<bool>(), 8usize),
            scores10 in prop::collection::vec(prop_score_f32(), 10usize),
            scores_len in 0..=10usize,
            gen_thr in prop_score_f64(),
            char_thr in prop_score_f64(),
            hide_rating in any::<bool>(),
            chars_first in any::<bool>(),
        ) {
            let names: Vec<String> = (0..cats.len())
                .map(|i| {
                    if empty_mask.get(i).copied().unwrap_or(false) {
                        String::new()
                    } else {
                        format!("t{i}")
                    }
                })
                .collect();
            let td = prop_tag_data(names.clone(), cats.iter().map(|s| s.to_string()).collect());
            let scores: Vec<f32> = scores10[..scores_len].to_vec();
            let tags = extract_tags_from_scores(&td, &scores, gen_thr, char_thr, hide_rating, chars_first);

            // Oracle: expected (name, category) set.
            let mut expected: Vec<(String, String, f64)> = Vec::new();
            for (i, cat) in cats.iter().enumerate() {
                if i >= scores.len() || names[i].is_empty() {
                    continue;
                }
                let s = scores[i] as f64;
                let keep = match *cat {
                    "character" => s >= char_thr,
                    "copyright" | "artist" | "general" | "meta" => s >= gen_thr,
                    "rating" => !hide_rating && s > 0.5,
                    _ => false,
                };
                if keep {
                    expected.push((names[i].clone(), cat.to_string(), s));
                }
            }
            let mut got_pairs: Vec<(String, String)> =
                tags.iter().map(|t| (t.name.clone(), t.category.clone())).collect();
            let mut exp_pairs: Vec<(String, String)> =
                expected.iter().map(|(n, c, _)| (n.clone(), c.clone())).collect();
            got_pairs.sort();
            exp_pairs.sort();
            assert_eq!(got_pairs, exp_pairs, "cats={cats:?} scores={scores:?}");
            for t in &tags {
                assert!(!t.name.is_empty());
                let exp = expected.iter().find(|(n, c, _)| n == &t.name && c == &t.category).unwrap();
                prop_close(t.confidence, exp.2);
            }
            if hide_rating {
                assert!(tags.iter().all(|t| t.category != "rating"));
            }
            let mut order: Vec<&str> = vec!["character", "copyright", "artist", "general", "meta"];
            if !hide_rating {
                order.push("rating");
            }
            if chars_first {
                prop_assert_category_blocks(&tags, &order);
            } else {
                prop_assert_descending(&tags);
            }
        }

        #[test]
        fn prop_extract_top_raw_tags_ranking(
            cats in prop::collection::vec(
                prop_token(vec!["general", "character", "rating"]),
                0..=8usize,
            ),
            empty_mask in prop::collection::vec(any::<bool>(), 8usize),
            scores10 in prop::collection::vec(prop_score_f32(), 10usize),
            scores_len in 0..=10usize,
            limit in 0..12usize,
        ) {
            let names: Vec<String> = (0..cats.len())
                .map(|i| {
                    if empty_mask.get(i).copied().unwrap_or(false) {
                        String::new()
                    } else {
                        format!("t{i}")
                    }
                })
                .collect();
            let td = prop_tag_data(names.clone(), cats.iter().map(|s| s.to_string()).collect());
            let scores: Vec<f32> = scores10[..scores_len].to_vec();
            let got = extract_top_raw_tags(&td, &scores, limit);
            assert!(got.len() <= limit.min(names.len().min(scores.len())));
            // Oracle mirrors the documented quirk: empty-name slots consume
            // the limit *before* filtering, so exclude them after truncation.
            let n = names.len().min(scores.len());
            let mut idxs: Vec<usize> = (0..n).collect();
            idxs.sort_by(|a, b| scores[*b].partial_cmp(&scores[*a]).unwrap_or(std::cmp::Ordering::Equal));
            let expected: Vec<usize> = idxs
                .into_iter()
                .take(limit.min(n))
                .filter(|i| !names[*i].is_empty())
                .collect();
            let got_desc: Vec<(String, String, f64)> =
                got.iter().map(|t| (t.name.clone(), t.category.clone(), t.confidence)).collect();
            let exp_desc: Vec<(String, String, f64)> = expected
                .iter()
                .map(|i| (names[*i].clone(), cats[*i].to_string(), scores[*i] as f64))
                .collect();
            assert_eq!(got_desc.len(), exp_desc.len(), "limit={limit} scores={scores:?} names={names:?}");
            for (g, e) in got_desc.iter().zip(&exp_desc) {
                assert_eq!(g.0, e.0);
                assert_eq!(g.1, e.1);
                prop_close(g.2, e.2);
            }
            prop_assert_descending(&got);
        }
    }

    proptest! {
        #![proptest_config(ProptestConfig::with_cases(48))]

        #[test]
        fn prop_aggregate_frame_scores_consistency(
            empty_idx in 0..=6usize,
            frames5 in prop::collection::vec(prop::collection::vec(prop_score_f32(), 6usize), 5usize),
            frame_count in 1..=5usize,
            frame_len in 0..=8usize,
            consistency in prop_scaled(0, 1000, 1000.0),
            gen_thr in prop_score_f64(),
            char_thr in prop_score_f64(),
            hide_rating in any::<bool>(),
            chars_first in any::<bool>(),
        ) {
            let mut names: Vec<String> = ["g1", "g2", "char1", "rating:general", "rating:questionable", "rating:explicit"]
                .iter().map(|s| s.to_string()).collect();
            if empty_idx < names.len() {
                names[empty_idx] = String::new();
            }
            let cats: Vec<String> = ["general", "general", "character", "rating", "rating", "rating"]
                .iter().map(|s| s.to_string()).collect();
            let td = prop_tag_data(names.clone(), cats.clone());
            let frames: Vec<Vec<f32>> = frames5[..frame_count]
                .iter()
                .map(|f| f.iter().take(frame_len).copied().collect())
                .collect();
            let got = aggregate_frame_scores(&td, &frames, gen_thr, char_thr, consistency, hide_rating, chars_first);

            // Oracle set of (name, category, mean-of-passing confidence).
            let mut expected: Vec<(String, String, f64)> = Vec::new();
            if frame_count == 1 {
                for (i, cat) in cats.iter().enumerate() {
                    if i >= frames[0].len() || names[i].is_empty() { continue; }
                    let s = frames[0][i] as f64;
                    let keep = match cat.as_str() {
                        "character" => s >= char_thr,
                        "rating" => !hide_rating && s > 0.5,
                        _ => s >= gen_thr,
                    };
                    if keep { expected.push((names[i].clone(), cat.clone(), s)); }
                }
            } else {
                let num_scores = frames.iter().map(|f| f.len()).min().unwrap_or(0);
                let min_hits = required_frame_hits(frame_count, consistency);
                for i in 0..3 {
                    if i >= num_scores || names[i].is_empty() { continue; }
                    let (thr, need) = if cats[i] == "character" { (char_thr, 1usize) } else { (gen_thr, min_hits) };
                    let passing: Vec<f64> = frames.iter().map(|f| f[i] as f64).filter(|s| *s >= thr).collect();
                    if passing.len() >= need && !passing.is_empty() {
                        expected.push((names[i].clone(), cats[i].clone(), passing.iter().sum::<f64>() / passing.len() as f64));
                    }
                }
                if !hide_rating {
                    let mut best: Option<(i64, f64, usize, f64)> = None;
                    for i in 3..6 {
                        if i >= num_scores || names[i].is_empty() { continue; }
                        let passing: Vec<f64> = frames.iter().map(|f| f[i] as f64).filter(|s| *s > 0.5).collect();
                        if passing.is_empty() { continue; }
                        let peak = frames.iter().map(|f| f[i] as f64).fold(f64::NEG_INFINITY, f64::max);
                        let sev = rating_severity(&names[i]).unwrap_or(-1);
                        let cand = (sev, peak, i, passing.iter().sum::<f64>() / passing.len() as f64);
                        if best.map(|b| (cand.0, cand.1) > (b.0, b.1)).unwrap_or(true) { best = Some(cand); }
                    }
                    if let Some((_, _, i, conf)) = best {
                        expected.push((names[i].clone(), "rating".into(), conf));
                    }
                }
            }
            let mut got_pairs: Vec<(String, String)> = got.iter().map(|t| (t.name.clone(), t.category.clone())).collect();
            let mut exp_pairs: Vec<(String, String)> = expected.iter().map(|e| (e.0.clone(), e.1.clone())).collect();
            got_pairs.sort();
            exp_pairs.sort();
            assert_eq!(got_pairs, exp_pairs, "frames={frames:?} cons={consistency} gen={gen_thr} char={char_thr} hide={hide_rating}");
            for t in &got {
                let e = expected.iter().find(|e| e.0 == t.name && e.1 == t.category).unwrap();
                prop_close(t.confidence, e.2);
            }
            if hide_rating {
                assert!(got.iter().all(|t| t.category != "rating"));
            }
            // Multi-frame picks at most one rating tag.
            if frame_count > 1 {
                assert!(got.iter().filter(|t| t.category == "rating").count() <= 1);
            }
            if chars_first {
                prop_assert_category_blocks(&got, &["character", "copyright", "artist", "general", "meta", "rating"]);
            } else {
                prop_assert_descending(&got);
            }
        }

        #[test]
        fn prop_required_frame_hits_and_multiframe_clamps(
            n in 0..20usize,
            extra_n in 0..=10usize,
            cons in prop_scaled(-500, 1500, 1000.0),
            extra_cons in prop_scaled(0, 1000, 1000.0),
            max_frames_raw in -20i64..80,
            cons_pct_raw in -50i64..200,
            dedup_raw in -100i64..100,
            enabled_kind in 0..5usize,
            clamp_kind in 0..3usize,
            clamp_val in -50i64..200,
        ) {
            let expected_hits = |frames: usize, c: f64| -> usize {
                (((c * frames as f64) - 1e-9).ceil() as usize).max(1)
            };
            assert_eq!(required_frame_hits(n, cons), expected_hits(n, cons));
            assert!(required_frame_hits(n, cons) >= 1);
            if n >= 1 && (0.0..=1.0).contains(&cons) {
                assert!(required_frame_hits(n, cons) <= n);
            }
            assert!(required_frame_hits(n, cons) <= required_frame_hits(n + extra_n, cons));
            assert!(required_frame_hits(n, cons) <= required_frame_hits(n, cons + extra_cons));

            let m = MultiFrameSettings {
                enabled: true,
                max_frames: max_frames_raw,
                consistency_percent: cons_pct_raw,
                dedup_max_distance: dedup_raw.max(0),
            };
            assert_eq!(m.effective_max_frames(), max_frames_raw.clamp(1, 32) as usize);
            prop_close(m.consistency(), cons_pct_raw.clamp(1, 100) as f64 / 100.0);
            let disabled = MultiFrameSettings { enabled: false, ..m.clone() };
            assert_eq!(disabled.effective_max_frames(), 1);

            let clamp_value = match clamp_kind {
                0 => json!(clamp_val),
                1 => json!("7"),
                _ => json!(true),
            };
            let expected_clamp = |lo: i64, hi: i64, dflt: i64| -> i64 {
                if clamp_kind == 0 { clamp_val.clamp(lo, hi) } else { dflt.clamp(lo, hi) }
            };
            assert_eq!(clamp_multi_frame_max_frames(Some(&clamp_value), 12), expected_clamp(1, 32, 12));
            assert_eq!(clamp_multi_frame_consistency(Some(&clamp_value), 30), expected_clamp(1, 100, 30));

            let mut wd = json!({
                "multi_frame_max_frames": max_frames_raw,
                "multi_frame_consistency": cons_pct_raw,
            });
            match enabled_kind {
                0 => {}
                1 => { wd["multi_frame_enabled"] = json!(true); }
                2 => { wd["multi_frame_enabled"] = json!(false); }
                3 => { wd["multi_frame_enabled"] = json!("yes"); }
                _ => { wd["multi_frame_enabled"] = json!(1); }
            }
            let settings = multi_frame_settings(&wd, dedup_raw);
            // Non-boolean enabled values fall back to the upstream default (true).
            assert_eq!(settings.enabled, enabled_kind != 2, "kind={enabled_kind}");
            assert_eq!(settings.max_frames, max_frames_raw.clamp(1, 32));
            assert_eq!(settings.consistency_percent, cons_pct_raw.clamp(1, 100));
            assert_eq!(settings.dedup_max_distance, dedup_raw.max(0));
        }

        #[test]
        fn prop_output_postprocessing_auto_sigmoid_and_temperature(
            raw in prop::collection::vec(prop_scaled(-500, 500, 10.0).prop_map(|x| x as f32), 0..=8usize),
            act_tok in prop_token(vec!["auto", "AUTO", " AuTo ", "sigmoid", "Sigmoid", "none", "bogus", ""]),
            temp_scaled in -100i64..2000,
            single_x in prop_scaled(-1000, 1000, 100.0),
        ) {
            let temp = temp_scaled as f64 / 100.0;
            let (probs, resolved) = apply_output_postprocessing(&raw, act_tok, temp);
            assert_eq!(probs.len(), raw.len());
            let act = act_tok.trim().to_lowercase();
            // Note: implementation lowercases but does not trim; trim here only
            // for the " AuTo " token, which therefore resolves as "none".
            let expected_resolved = if act_tok.to_lowercase() == "auto" {
                if raw.is_empty() {
                    "none"
                } else {
                    let minv = raw.iter().copied().fold(f32::INFINITY, f32::min);
                    let maxv = raw.iter().copied().fold(f32::NEG_INFINITY, f32::max);
                    if minv < -1e-4 || maxv > 1.0 + 1e-4 { "sigmoid" } else { "none" }
                }
            } else if act_tok.to_lowercase() == "sigmoid" {
                "sigmoid"
            } else {
                "none"
            };
            let _ = act;
            assert_eq!(resolved, expected_resolved, "act={act_tok:?} raw={raw:?}");
            let temp_eff = temp.max(0.05);
            if resolved == "sigmoid" {
                assert!(probs.iter().all(|p| p.is_finite() && (0.0..=1.0).contains(p)), "probs={probs:?}");
            } else if (temp_eff - 1.0).abs() < 1e-6 {
                assert_eq!(probs, raw, "temp~1 must be identity for none");
            } else {
                assert!(probs.iter().all(|p| p.is_finite() && (0.0..=1.0).contains(p)), "probs={probs:?}");
            }
            // Sigmoid path is monotone in the raw score.
            let mut sorted = raw.clone();
            sorted.sort_by(|a, b| a.partial_cmp(b).unwrap_or(std::cmp::Ordering::Equal));
            let (sprobs, sres) = apply_output_postprocessing(&sorted, "sigmoid", temp);
            assert_eq!(sres, "sigmoid");
            for w in sprobs.windows(2) {
                assert!(w[0] <= w[1] + 1e-6, "sigmoid not monotone: {sprobs:?}");
            }
            // Higher temperature pulls probabilities toward 0.5.
            let (p1, _) = apply_output_postprocessing(&[single_x as f32], "sigmoid", 1.0);
            let (p5, _) = apply_output_postprocessing(&[single_x as f32], "sigmoid", 5.0);
            assert!((p5[0] as f64 - 0.5).abs() <= (p1[0] as f64 - 0.5).abs() + 1e-6);
            // Empty input resolves to none with empty output.
            let (eprobs, eres) = apply_output_postprocessing(&[], "auto", temp);
            assert!(eprobs.is_empty() && eres == "none");
        }

        #[test]
        fn prop_blacklist_wildcard_matching_reference(
            pattern in prop_text(vec!['a', 'b', 'A', '*', '?', '_', 'é', '[', ']', '\\'], 9),
            text in prop_text(vec!['a', 'b', 'A', '_', 'é', '[', ']', '*', '?'], 9),
            patterns in prop::collection::vec(
                prop_text(vec!['A', 'b', '*', '?', '_'], 6),
                0..=4usize,
            ),
        ) {
            assert_eq!(
                wildcard_match(&pattern, &text),
                prop_ref_wildcard_match(&pattern, &text),
                "pattern={pattern:?} text={text:?}"
            );
            // Malformed / degenerate patterns never panic and match literally
            // except for '*' and '?'.
            for p in ["", "***", "???", "[", "\\", "[a-", "*?*?*", "..", "a**b"] {
                let _ = wildcard_match(p, &text);
                let _ = wildcard_match(&pattern, p);
            }
            assert!(wildcard_match("*", &text));
            assert!(wildcard_match("", ""));
            assert!(!wildcard_match("", "a"));
            assert!(wildcard_match("?", "é"));
            let compiled = compile_blacklist(&patterns);
            let expected: Vec<String> = patterns.iter().map(|p| p.to_lowercase()).collect();
            assert_eq!(compiled, expected);
        }

        #[test]
        fn prop_filter_tags_blacklist(
            tags_in in prop::collection::vec(
                (
                    prop_token(vec!["blue_hair", "Blue_Hair", "hatsune_miku", "1girl", "a", "é_tag", "", "x"]),
                    prop_token(vec!["general", "character", " General ", "CHARACTER", "rating", "bogus"]),
                ),
                0..=6usize,
            ),
            patterns in prop::collection::vec(
                prop_text(vec!['b', 'B', 'l', '*', '?', '_', 'h', 'é'], 7),
                0..=4usize,
            ),
            cat_patterns in prop::collection::vec(
                prop_token(vec!["general", " CHARACTER ", "rating", "bogus", ""]),
                0..=3usize,
            ),
        ) {
            let tags: Vec<PredictedTag> = tags_in
                .iter()
                .map(|(n, c)| PredictedTag::new(n, c, 0.9))
                .collect();
            let cat_patterns_owned: Vec<String> = cat_patterns.iter().map(|c| c.to_string()).collect();
            let got = filter_tags_blacklist(tags, &patterns, &cat_patterns_owned);
            let cat_set: HashSet<String> = cat_patterns.iter().map(|c| c.trim().to_lowercase()).collect();
            let expected: Vec<(String, String)> = tags_in
                .iter()
                .filter(|(name, cat)| {
                    if cat_set.contains(&cat.trim().to_lowercase()) {
                        return false;
                    }
                    !patterns.iter().any(|p| prop_ref_wildcard_match(&p.to_lowercase(), &name.to_lowercase()))
                })
                .map(|(n, c)| (n.to_string(), c.to_string()))
                .collect();
            let got_pairs: Vec<(String, String)> =
                got.iter().map(|t| (t.name.clone(), t.category.clone())).collect();
            assert_eq!(got_pairs, expected, "patterns={patterns:?} cats={cat_patterns:?} tags={tags_in:?}");
        }

        #[test]
        fn prop_prepare_image_shapes_layouts_colors_and_padding(
            w in 1..=24u32,
            h in 1..=24u32,
            size in prop::sample::select(vec![8usize, 16, 24]),
            r in 0..=255u8,
            g in 0..=255u8,
            b in 0..=255u8,
            layout_tok in prop_token(vec!["nhwc", "nchw", "auto", "bogus"]),
            detected in any::<bool>(),
            color_tok in prop_token(vec!["bgr", "rgb", "BGR", "bogus"]),
            norm_tok in prop_token(vec!["none_255", "zero_to_one", "minus_one_to_one", "imagenet", "custom", "bogus"]),
            resize_tok in prop_token(vec!["pad_white", "pad_black", "stretch", "bogus"]),
            interp_tok in prop_token(vec!["bicubic", "bilinear", "lanczos", "bogus"]),
            pad_resize_tok in prop_token(vec!["pad_white", "pad_black", "stretch"]),
        ) {
            let img = image::DynamicImage::ImageRgb8(image::RgbImage::from_pixel(w, h, image::Rgb([r, g, b])));
            let base = ModelInferenceConfig {
                input_size: size as i64,
                input_layout: layout_tok.into(),
                color_space: color_tok.into(),
                normalization: norm_tok.into(),
                resize_mode: resize_tok.into(),
                interpolation: interp_tok.into(),
                ..Default::default()
            };
            let (vals, dims) = prepare_image(&img, &base, detected);
            let expect_nchw = match layout_tok {
                "auto" => detected,
                "nchw" => true,
                _ => false,
            };
            let sz = size;
            if expect_nchw {
                assert_eq!(dims, vec![3, sz, sz], "layout={layout_tok} detected={detected}");
            } else {
                assert_eq!(dims, vec![sz, sz, 3], "layout={layout_tok} detected={detected}");
            }
            assert_eq!(vals.len(), sz * sz * 3);
            assert!(vals.iter().all(|v| v.is_finite()), "norm={norm_tok} vals non-finite");

            // NHWC -> NCHW is an exact transpose for every other setting.
            let mut cfg_hwc = base.clone();
            cfg_hwc.input_layout = "nhwc".into();
            let mut cfg_chw = base.clone();
            cfg_chw.input_layout = "nchw".into();
            let (hwc, _) = prepare_image(&img, &cfg_hwc, detected);
            let (chw, _) = prepare_image(&img, &cfg_chw, detected);
            for i in 0..sz * sz {
                for c in 0..3 {
                    assert_eq!(chw[c * sz * sz + i], hwc[i * 3 + c], "transpose mismatch");
                }
            }
            // BGR is an exact R<->B swap in NHWC with no normalization.
            let mut cfg_rgb = base.clone();
            cfg_rgb.input_layout = "nhwc".into();
            cfg_rgb.color_space = "rgb".into();
            cfg_rgb.normalization = "none_255".into();
            let mut cfg_bgr = cfg_rgb.clone();
            cfg_bgr.color_space = "bgr".into();
            let (rgb_vals, _) = prepare_image(&img, &cfg_rgb, detected);
            let (bgr_vals, _) = prepare_image(&img, &cfg_bgr, detected);
            for i in 0..sz * sz {
                assert_eq!(bgr_vals[i * 3], rgb_vals[i * 3 + 2]);
                assert_eq!(bgr_vals[i * 3 + 1], rgb_vals[i * 3 + 1]);
                assert_eq!(bgr_vals[i * 3 + 2], rgb_vals[i * 3]);
            }

            // Padding / stretch behaviour on a solid colour with a dedicated
            // cfg and geometry clamped to >= 4px so letterboxed content has
            // a guaranteed-interior region (thin stripes can blend away
            // entirely under interpolation filters).
            let pw = w.clamp(4, 24);
            let ph = h.clamp(4, 24);
            let pad_img = image::DynamicImage::ImageRgb8(image::RgbImage::from_pixel(pw, ph, image::Rgb([r, g, b])));
            let mut pad_cfg = base.clone();
            pad_cfg.input_layout = "nhwc".into();
            pad_cfg.color_space = "rgb".into();
            pad_cfg.normalization = "none_255".into();
            pad_cfg.resize_mode = pad_resize_tok.into();
            pad_cfg.interpolation = "bilinear".into();
            let (pad_vals, pad_dims) = prepare_image(&pad_img, &pad_cfg, false);
            assert_eq!(pad_dims, vec![sz, sz, 3]);
            let corner = |vals: &[f32], x: usize, y: usize| -> [f32; 3] {
                let base_i = (y * sz + x) * 3;
                [vals[base_i], vals[base_i + 1], vals[base_i + 2]]
            };
            let center = corner(&pad_vals, sz / 2, sz / 2);
            // The image content always survives letterboxing somewhere; the
            // exact centre pixel is only guaranteed to be content when the
            // aspect ratio is at most 2:1 (extreme ratios can centre-pad
            // the content off the middle pixel).
            if pw.max(ph) <= 2 * pw.min(ph) {
                let has_color_pixel = pad_vals
                    .as_chunks::<3>().0.iter()
                    .any(|px| px.iter().zip([r, g, b]).all(|(got, want)| (got - want as f32).abs() <= 2.0));
                assert!(has_color_pixel, "no ({r},{g},{b}) pixel survived resize={pad_resize_tok} {pw}x{ph}->{sz}");
            }
            if pw.max(ph) <= 2 * pw.min(ph) {
                for (got, want) in center.iter().zip([r, g, b]) {
                    assert!((got - want as f32).abs() <= 2.0, "center {center:?} want {:?}", [r, g, b]);
                }
            }
            if pad_resize_tok == "stretch" {
                for px in pad_vals.as_chunks::<3>().0 {
                    for (got, want) in px.iter().zip([r, g, b]) {
                        assert!((got - want as f32).abs() <= 2.0, "stretch pixel {px:?}");
                    }
                }
            } else if pw != ph {
                let corners = [
                    corner(&pad_vals, 0, 0),
                    corner(&pad_vals, sz - 1, 0),
                    corner(&pad_vals, 0, sz - 1),
                    corner(&pad_vals, sz - 1, sz - 1),
                ];
                if pad_resize_tok == "pad_black" {
                    // Corner is canvas-black iff the centred content rect does
                    // not reach it (scaled size can still equal the full
                    // extent on one axis for near-square inputs); otherwise
                    // it is the (solid) content colour.
                    let scale = (sz as f64 / ph as f64).min(sz as f64 / pw as f64);
                    let nw = ((pw as f64 * scale) as u32).max(1) as usize;
                    let nh = ((ph as f64 * scale) as u32).max(1) as usize;
                    let ox = (sz - nw) / 2;
                    let oy = (sz - nh) / 2;
                    let right_pad = sz - nw - ox;
                    let bottom_pad = sz - nh - oy;
                    let is_pad = [ox > 0 || oy > 0, right_pad > 0 || oy > 0, ox > 0 || bottom_pad > 0, right_pad > 0 || bottom_pad > 0];
                    for (corner_px, pad_expected) in corners.iter().zip(is_pad) {
                        if pad_expected {
                            assert_eq!(*corner_px, [0.0, 0.0, 0.0], "pad_black corners {corners:?} {pw}x{ph}->{sz}");
                        } else {
                            for (got, want) in corner_px.iter().zip([r, g, b]) {
                                assert!((got - want as f32).abs() <= 2.0, "pad_black content corner {corner_px:?} want {:?}", [r, g, b]);
                            }
                        }
                    }
                } else {
                    // pad_white: corners are white-pad pixels, possibly
                    // blended toward the content colour by the bilinear
                    // resize (non-negative weights), so each channel lies
                    // between the content colour and 255.
                    for corner_px in &corners {
                        for (got, want) in corner_px.iter().zip([r, g, b]) {
                            assert!(*got >= want as f32 - 2.0 && *got <= 255.0, "pad_white corner {corner_px:?} content {:?}", [r, g, b]);
                        }
                    }
                }
            }
        }
    }

    proptest! {
        #![proptest_config(ProptestConfig::with_cases(40))]

        #[test]
        fn prop_label_csv_quoted_roundtrip(
            rows in prop::collection::vec(
                (
                    prop_text(vec!['a', 'b', 'é', ',', '"', ' ', '_', '-'], 8),
                    prop_token(vec!["0", "1", "3", "4", "5", "9", "general", "character", "series", "style", "meta", "rating", "bogus", " 4 "]),
                ),
                1..=5usize,
            ),
            header_kind in 0..5usize,
        ) {
            let dir = prop_temp_dir("csv");
            let (header, has_cat) = match header_kind {
                0 => ("name,category", true),
                1 => ("tag,category", true),
                2 => ("TAG_NAME,Category", true),
                3 => ("name", false),
                _ => ("tag", false),
            };
            let mut content = format!("{header}\n");
            let mut exp_names: Vec<String> = Vec::new();
            let mut exp_cats: Vec<String> = Vec::new();
            for (mid, cat_tok) in &rows {
                let name = format!("x{mid}y");
                let escaped = format!("\"{}\"", name.replace('"', "\"\""));
                if has_cat {
                    content.push_str(&format!("{escaped},{cat_tok}\n"));
                    exp_cats.push(prop_expected_category_string(cat_tok).to_string());
                } else {
                    content.push_str(&format!("{escaped}\n"));
                    exp_cats.push("general".into());
                }
                exp_names.push(name);
            }
            let path = dir.join("selected_tags.csv");
            std::fs::write(&path, &content).unwrap();
            let td = parse_label_data(&path).unwrap_or_else(|e| panic!("csv parse failed: {e} content={content:?}"));
            assert_eq!(td.names, exp_names, "content={content:?}");
            assert_eq!(td.categories, exp_cats, "content={content:?}");
            assert_eq!(td.label_format, "csv");
            assert!(!td.is_pixai);
            assert_eq!(td.num_labels(), exp_names.len());
            let _ = std::fs::remove_dir_all(&dir);
        }

        #[test]
        fn prop_label_txt_roundtrip(
            lines in prop::collection::vec(
                prop_text(vec!['a', 'b', ' ', '_', 'é', '-', '\t'], 12),
                0..=8usize,
            ),
        ) {
            let dir = prop_temp_dir("txt");
            let path = dir.join("tags.txt");
            std::fs::write(&path, lines.join("\n")).unwrap();
            let expected: Vec<String> = lines
                .iter()
                .map(|l| l.trim().to_string())
                .filter(|l| !l.is_empty())
                .collect();
            match parse_label_data(&path) {
                Ok(td) => {
                    assert_eq!(td.names, expected, "lines={lines:?}");
                    assert_eq!(td.categories, vec!["general".to_string(); expected.len()]);
                    assert_eq!(td.label_format, "txt");
                    assert!(!expected.is_empty());
                    assert!(!td.is_pixai);
                }
                Err(_) => assert!(expected.is_empty(), "lines={lines:?} expected {expected:?}"),
            }
            let _ = std::fs::remove_dir_all(&dir);
        }

        #[test]
        fn prop_label_data_arbitrary_never_panics(
            text in prop_text(vec!['a', '\n', '\r', ',', '"', '{', '}', '[', ']', ':', ' ', 'é', '\t', ';', '0'], 48),
            bytes in prop::collection::vec(any::<u8>(), 0..=48usize),
            ext_tok in prop_token(vec!["csv", "json", "txt", "JSON", "dat", ""]),
            use_bytes in any::<bool>(),
        ) {
            let dir = prop_temp_dir("arbitrary");
            let filename = if ext_tok.is_empty() {
                "labels".to_string()
            } else {
                format!("labels.{ext_tok}")
            };
            let path = dir.join(&filename);
            if use_bytes {
                std::fs::write(&path, &bytes).unwrap();
            } else {
                std::fs::write(&path, &text).unwrap();
            }
            // Must never panic; Ok results must satisfy structural invariants.
            if let Ok(td) = parse_label_data(&path) {
                assert_eq!(td.names.len(), td.categories.len(), "ext={ext_tok}");
                assert!(td.names.iter().any(|n| !n.trim().is_empty()));
                assert!(["csv", "pixai_json", "pixai_v09_json", "camie_json", "dict_json", "list_json", "txt"].contains(&td.label_format.as_str()), "format={}", td.label_format);
                assert_eq!(td.is_pixai, td.label_format.starts_with("pixai"), "format={}", td.label_format);
                assert!(td.categories.iter().all(|c| ["general", "artist", "copyright", "character", "meta", "rating"].contains(&c.as_str())));
            }
            let _ = std::fs::remove_dir_all(&dir);
        }

        #[test]
        fn prop_label_pixai_json_offsets(
            cats_in in prop::collection::vec(
                (
                    prop_token(vec!["general", "character", "artist", "copyright", "meta", "rating", "bogus", "4"]),
                    prop::collection::vec(prop_text(vec!['a', 'b', '_', 'é', '1'], 6), 0..=3usize),
                ),
                1..=3usize,
            ),
            num_mode in 0..3usize,
            num_extra in 0..3usize,
        ) {
            let dir = prop_temp_dir("pixai");
            let mut categories = Vec::new();
            let mut exp_names: Vec<String> = Vec::new();
            let mut exp_cats: Vec<String> = Vec::new();
            let mut offset: i64 = 0;
            for (cat_tok, tags) in &cats_in {
                // Tags are generated without spaces; force non-empty cores.
                let clean_tags: Vec<String> = tags.iter().map(|t| format!("t{t}")).collect();
                categories.push(json!({
                    "name": cat_tok,
                    "offset": offset,
                    "count": clean_tags.len(),
                    "tags": clean_tags,
                }));
                for t in &clean_tags {
                    exp_names.push(t.clone());
                    exp_cats.push(prop_expected_category_string(cat_tok).to_string());
                }
                offset += clean_tags.len() as i64;
            }
            let total = offset;
            let n = match num_mode {
                0 => total,
                1 => total,
                _ => total + num_extra as i64,
            };
            while (exp_names.len() as i64) < n {
                exp_names.push(String::new());
                exp_cats.push("general".into());
            }
            let mut obj = Map::new();
            if num_mode != 0 {
                obj.insert("num_classes".into(), json!(n));
            }
            obj.insert("categories".into(), Value::Array(categories));
            let path = dir.join("tags.json");
            std::fs::write(&path, Value::Object(obj).to_string()).unwrap();
            match parse_label_data(&path) {
                Ok(td) => {
                    assert!(exp_names.iter().any(|s| !s.is_empty()), "cats_in={cats_in:?}");
                    assert_eq!(td.names, exp_names);
                    assert_eq!(td.categories, exp_cats);
                    assert!(td.is_pixai);
                    assert_eq!(td.label_format, "pixai_json");
                }
                Err(_) => assert!(
                    !exp_names.iter().any(|s| !s.is_empty()),
                    "cats_in={cats_in:?} num_mode={num_mode} n={n}"
                ),
            }
            let _ = std::fs::remove_dir_all(&dir);
        }

        #[test]
        fn prop_label_camie_json_wrappers(
            mids in prop::collection::vec(prop_text(vec!['a', 'b', '_', 'é'], 6), 5usize),
            n_tags in 1..=5usize,
            cat_slots in prop::collection::vec(
                prop::option::of(prop_token(vec!["0", "4", "character", "series", "bogus", "9"])),
                5usize,
            ),
            wrapper in 0..3usize,
        ) {
            let dir = prop_temp_dir("camie");
            let tags: Vec<String> = (0..n_tags).map(|i| format!("t{i}_{}", mids[i])).collect();
            let mut idx_to_tag = Map::new();
            let mut tag_to_cat = Map::new();
            let mut exp_cats: Vec<String> = Vec::new();
            for (i, tag) in tags.iter().enumerate() {
                idx_to_tag.insert(i.to_string(), json!(tag));
                match &cat_slots[i] {
                    Some(tok) => {
                        tag_to_cat.insert(tag.clone(), json!(tok));
                        exp_cats.push(prop_expected_category_string(tok).to_string());
                    }
                    None => exp_cats.push("general".into()),
                }
            }
            let mapping = json!({"idx_to_tag": idx_to_tag, "tag_to_category": tag_to_cat});
            let payload = match wrapper {
                0 => json!({"dataset_info": {"tag_mapping": mapping}}),
                1 => json!({"tag_mapping": mapping}),
                _ => {
                    let mut top = Map::new();
                    top.insert("idx_to_tag".into(), mapping.get("idx_to_tag").unwrap().clone());
                    top.insert("tag_to_category".into(), mapping.get("tag_to_category").unwrap().clone());
                    Value::Object(top)
                }
            };
            let path = dir.join("tags.json");
            std::fs::write(&path, payload.to_string()).unwrap();
            let td = parse_label_data(&path).unwrap_or_else(|e| panic!("camie parse failed: {e} payload={payload}"));
            assert_eq!(td.names, tags, "payload={payload}");
            assert_eq!(td.categories, exp_cats, "payload={payload}");
            assert_eq!(td.label_format, "camie_json");
            assert!(!td.is_pixai);
            let _ = std::fs::remove_dir_all(&dir);
        }

        #[test]
        fn prop_label_json_dict_and_list_shapes(
            mids in prop::collection::vec(prop_text(vec!['a', 'b', '_', 'é'], 6), 8usize),
            n_tags in 1..=5usize,
            cat_slots in prop::collection::vec(
                prop_token(vec!["general", "character", "series", "0", "4", "bogus"]),
                8usize,
            ),
            variant in 0..5usize,
            extra_empty in any::<bool>(),
        ) {
            let dir = prop_temp_dir("dictlist");
            let tags: Vec<String> = (0..n_tags).map(|i| format!("t{i}_{}", mids[i])).collect();
            let (payload, exp_names, exp_cats, exp_format): (Value, Vec<String>, Vec<String>, &str) = match variant {
                0 => {
                    // {"tag": idx} with reversed indices.
                    let mut obj = Map::new();
                    let mut names = vec![String::new(); n_tags];
                    for (i, tag) in tags.iter().enumerate() {
                        let idx = n_tags - 1 - i;
                        obj.insert(tag.clone(), json!(idx));
                        names[idx] = tag.clone();
                    }
                    (Value::Object(obj), names, vec!["general".to_string(); n_tags], "dict_json")
                }
                1 => {
                    let mut obj = Map::new();
                    for (i, tag) in tags.iter().enumerate() {
                        obj.insert(i.to_string(), json!(tag));
                    }
                    (Value::Object(obj), tags.clone(), vec!["general".to_string(); n_tags], "dict_json")
                }
                2 => {
                    let mut obj = Map::new();
                    let mut cats = Vec::new();
                    for (i, tag) in tags.iter().enumerate() {
                        obj.insert(i.to_string(), json!({"name": tag, "category": cat_slots[i]}));
                        cats.push(prop_expected_category_string(cat_slots[i]).to_string());
                    }
                    (Value::Object(obj), tags.clone(), cats, "dict_json")
                }
                3 => {
                    let mut arr: Vec<Value> = tags.iter().map(|t| json!(t)).collect();
                    let mut names = tags.clone();
                    if extra_empty {
                        arr.push(json!(""));
                        names.push(String::new());
                    }
                    let cats = names.iter().map(|_| "general".to_string()).collect();
                    (Value::Array(arr), names, cats, "list_json")
                }
                _ => {
                    let mut arr: Vec<Value> = Vec::new();
                    let mut cats = Vec::new();
                    for (i, tag) in tags.iter().enumerate() {
                        if i % 2 == 0 {
                            arr.push(json!({"name": tag, "category": cat_slots[i]}));
                            cats.push(prop_expected_category_string(cat_slots[i]).to_string());
                        } else {
                            arr.push(json!(tag));
                            cats.push("general".into());
                        }
                    }
                    (Value::Array(arr), tags.clone(), cats, "list_json")
                }
            };
            let path = dir.join("tags.json");
            std::fs::write(&path, payload.to_string()).unwrap();
            let td = parse_label_data(&path).unwrap_or_else(|e| panic!("dict/list parse failed: {e} payload={payload}"));
            assert_eq!(td.names, exp_names, "variant={variant} payload={payload}");
            assert_eq!(td.categories, exp_cats, "variant={variant} payload={payload}");
            assert_eq!(td.label_format, exp_format);
            assert!(!td.is_pixai);
            let _ = std::fs::remove_dir_all(&dir);
        }
    }

    fn prop_external_url_ok(raw: &str) -> bool {
        let url = raw.trim();
        if url.is_empty() {
            return false;
        }
        let Some((scheme, rest)) = url.split_once("://") else {
            return false;
        };
        if !scheme.eq_ignore_ascii_case("http") && !scheme.eq_ignore_ascii_case("https") {
            return false;
        }
        let authority = rest.split('/').next().unwrap_or_default();
        let hostport = authority.rsplit('@').next().unwrap_or(authority);
        let host = if hostport.starts_with('[') {
            hostport
                .split(']')
                .next()
                .unwrap_or_default()
                .trim_start_matches('[')
        } else {
            hostport.split(':').next().unwrap_or_default()
        };
        let host_l = host.trim().to_lowercase();
        if host_l.is_empty() {
            return false;
        }
        if ["metadata.google.internal", "metadata.goog", "instance-data"].contains(&host_l.as_str())
        {
            return false;
        }
        if let Ok(ip) = host_l.parse::<std::net::IpAddr>() {
            let blocked = match ip {
                std::net::IpAddr::V4(v4) => {
                    v4.is_link_local() || v4.is_unspecified() || v4.is_multicast()
                }
                std::net::IpAddr::V6(v6) => {
                    v6.is_unicast_link_local() || v6.is_unspecified() || v6.is_multicast()
                }
            };
            if blocked {
                return false;
            }
        }
        true
    }

    proptest! {
        #![proptest_config(ProptestConfig::with_cases(48))]

        #[test]
        fn prop_external_url_validation_matrix(
            scheme_tok in prop_token(vec!["http", "https", "HTTP", "HtTpS", "ftp", "file", "ws", "", "http "]),
            host_tok in prop_token(vec![
                "127.0.0.1", "localhost", "192.168.1.5", "10.0.0.2", "172.16.0.1",
                "169.254.169.254", "169.254.1.1", "0.0.0.0", "224.0.0.1", "255.255.255.255",
                "metadata.google.internal", "METADATA.GOOG", "instance-data",
                "example.com", "tagger.example.com", "8.8.8.8", "",
                "8.8.8.8:9000", "user@8.8.8.8", "user:pw@127.0.0.1:8000",
                "[::1]", "[::1]:8000", "[fe80::1]", "[ff02::1]", "[2606:4700:4700::1111]",
                "[::]",
            ]),
            suffix_tok in prop_token(vec!["", "/", "/v1", "/v1///", ":8080/p?q=1", "/predict"]),
            pad_tok in prop_token(vec!["", " ", "  ", "\t"]),
            raw_text in prop_text(vec!['a', ':', '/', '.', '@', '[', ']', 'h', 't', 'p', 's', '1', ' '], 30),
            use_arbitrary in any::<bool>(),
        ) {
            let raw = if use_arbitrary {
                raw_text.clone()
            } else {
                format!("{pad_tok}{scheme_tok}://{host_tok}{suffix_tok}{pad_tok}")
            };
            let expected_ok = prop_external_url_ok(&raw);
            match validate_external_url(&raw) {
                Ok(normalized) => {
                    assert!(expected_ok, "raw={raw:?} unexpectedly ok -> {normalized}");
                    assert_eq!(normalized, raw.trim().trim_end_matches('/'));
                    assert!(!normalized.ends_with('/'), "raw={raw:?}");
                }
                Err(e) => {
                    assert!(!expected_ok, "raw={raw:?} unexpectedly err: {e}");
                    assert!(matches!(e, ExternalError::Config(_)));
                    assert_eq!(e.http_status(), 400);
                }
            }
        }

        #[test]
        fn prop_merge_external_settings_provider_url_apikey(
            provider_tok in prop_token(vec![
                "blombooru_tagger", "danbooru_autotagger", "generic", " generic ",
                "GENERIC", "bogus", "", "__omit__",
            ]),
            url_tok in prop_token(vec![
                "https://tagger.example.com/v1", "http://127.0.0.1:8000/", "http://192.168.1.9:9000",
                "ftp://x", "http://169.254.169.254", "http://metadata.google.internal", "", "__omit__",
            ]),
            api_text in prop_text(vec!['s', 'e', 'c', ' ', 'x', 'é'], 12),
            api_mode in 0..5usize,
        ) {
            let existing = json!({
                "provider": "generic",
                "url": "https://old.example.com",
                "api_key": "old-secret-xyz",
                "timeout_seconds": 60,
                "model_settings": {},
            });
            let mut incoming = Map::new();
            if provider_tok != "__omit__" {
                incoming.insert("provider".into(), json!(provider_tok));
            }
            if url_tok != "__omit__" {
                incoming.insert("url".into(), json!(url_tok));
            }
            match api_mode {
                0 => {}
                1 => { incoming.insert("api_key".into(), json!("***")); }
                2 => { incoming.insert("api_key".into(), json!(api_text.clone())); }
                3 => { incoming.insert("api_key".into(), json!("   ")); }
                _ => { incoming.insert("api_key".into(), json!(42)); }
            }
            let incoming_v = Value::Object(incoming);
            let provider_trimmed = provider_tok.trim();
            let provider_valid = ["blombooru_tagger", "danbooru_autotagger", "generic"].contains(&provider_trimmed);
            let result = merge_external_settings(&existing, &incoming_v);
            let url_trimmed = url_tok.trim();
            if provider_tok != "__omit__" && !provider_valid {
                let e = result.unwrap_err();
                assert_eq!(e.message_key(), "admin.ai_tagger.error_external_invalid_provider");
                assert_eq!(e.http_status(), 400);
            } else if url_tok != "__omit__" && !url_trimmed.is_empty() && !prop_external_url_ok(url_trimmed) {
                let e = result.unwrap_err();
                assert!(matches!(e, ExternalError::Config(_)), "err={e:?}");
                assert_eq!(e.http_status(), 400);
            } else {
            let merged = result.unwrap_or_else(|e| panic!("merge failed: {e:?}"));
            let exp_provider = if provider_tok == "__omit__" { "generic" } else { provider_trimmed };
            assert_eq!(merged["provider"], json!(exp_provider));
            let exp_url: String = if url_tok == "__omit__" {
                "https://old.example.com".into()
            } else if url_trimmed.is_empty() {
                String::new()
            } else {
                url_trimmed.trim_end_matches('/').to_string()
            };
            assert_eq!(merged["url"], json!(exp_url));
            let exp_key: String = match api_mode {
                0 | 1 => "old-secret-xyz".into(),
                2 => api_text.trim().to_string(),
                _ => String::new(),
            };
            assert_eq!(merged["api_key"], json!(exp_key), "api_mode={api_mode} text={api_text:?}");
            assert_eq!(merged["timeout_seconds"], json!(60));
            assert!(merged["model_settings"].is_object());
            }
        }

        #[test]
        fn prop_merge_external_settings_other_fields(
            enabled_kind in 0..6usize,
            auth_header in prop_text(vec!['X', '-', 'K', ' ', 'é'], 10),
            auth_prefix in prop_text(vec!['B', 'e', ' ', 'x'], 8),
            req_fmt_tok in prop_token(vec!["multipart", "json_base64", "bogus", "", " multipart "]),
            image_field in prop_text(vec!['f', 'i', 'l', 'e', ' ', 'x'], 8),
            base64_kind in 0..4usize,
            model_name_in in prop_text(vec!['m', ' ', 'x'], 8),
            timeout_kind in 0..4usize,
            timeout_scaled in prop_scaled(-1000, 100000, 100.0),
            fallback_kind in 0..4usize,
            ms_kind in 0..4usize,
        ) {
            let existing = json!({
                "provider": "generic",
                "enabled": true,
                "auth_header": "Authorization",
                "auth_prefix": "Bearer",
                "request_format": "multipart",
                "image_field": "file",
                "base64_data_uri": true,
                "model_name": "old-model",
                "timeout_seconds": 77,
                "fallback_to_local": true,
                "model_settings": {"keep": 1},
                "custom_unknown": "keepme",
            });
            let mut incoming = Map::new();
            match enabled_kind {
                0 => {}
                1 => { incoming.insert("enabled".into(), json!(true)); }
                2 => { incoming.insert("enabled".into(), json!(false)); }
                3 => { incoming.insert("enabled".into(), json!(1)); }
                4 => { incoming.insert("enabled".into(), json!("yes")); }
                _ => { incoming.insert("enabled".into(), Value::Null); }
            }
            incoming.insert("auth_header".into(), json!(auth_header.clone()));
            incoming.insert("auth_prefix".into(), json!(auth_prefix.clone()));
            incoming.insert("request_format".into(), json!(req_fmt_tok));
            incoming.insert("image_field".into(), json!(image_field.clone()));
            match base64_kind {
                0 => {}
                1 => { incoming.insert("base64_data_uri".into(), json!(true)); }
                2 => { incoming.insert("base64_data_uri".into(), json!(false)); }
                _ => { incoming.insert("base64_data_uri".into(), json!("no")); }
            }
            incoming.insert("model_name".into(), json!(model_name_in.clone()));
            match timeout_kind {
                0 => {}
                1 => { incoming.insert("timeout_seconds".into(), json!(timeout_scaled)); }
                2 => { incoming.insert("timeout_seconds".into(), json!("30")); }
                _ => { incoming.insert("timeout_seconds".into(), json!(true)); }
            }
            match fallback_kind {
                0 => {}
                1 => { incoming.insert("fallback_to_local".into(), json!(true)); }
                2 => { incoming.insert("fallback_to_local".into(), json!(false)); }
                _ => { incoming.insert("fallback_to_local".into(), Value::Null); }
            }
            match ms_kind {
                0 => {}
                1 => { incoming.insert("model_settings".into(), json!({"m": 2})); }
                2 => { incoming.insert("model_settings".into(), json!([1, 2])); }
                _ => { incoming.insert("model_settings".into(), Value::Null); }
            }
            let merged = merge_external_settings(&existing, &Value::Object(incoming))
                .unwrap_or_else(|e| panic!("merge failed: {e:?}"));
            let exp_enabled = !matches!(enabled_kind, 2..=4);
            assert_eq!(merged["enabled"], json!(exp_enabled), "enabled_kind={enabled_kind}");
            let exp_header = if auth_header.trim().is_empty() { "Authorization".to_string() } else { auth_header.trim().to_string() };
            assert_eq!(merged["auth_header"], json!(exp_header));
            assert_eq!(merged["auth_prefix"], json!(auth_prefix.trim()));
            let exp_fmt = if ["multipart", "json_base64"].contains(&req_fmt_tok.trim()) {
                req_fmt_tok.trim().to_string()
            } else {
                "multipart".to_string()
            };
            assert_eq!(merged["request_format"], json!(exp_fmt));
            let exp_field = if image_field.trim().is_empty() { "file".to_string() } else { image_field.trim().to_string() };
            assert_eq!(merged["image_field"], json!(exp_field));
            let exp_b64 = base64_kind == 1 || (base64_kind == 0);
            // kind0 keeps existing true; kind1 true; kind2/3 false.
            assert_eq!(merged["base64_data_uri"], json!(exp_b64), "base64_kind={base64_kind}");
            assert_eq!(merged["model_name"], json!(model_name_in.trim()));
            let exp_timeout = if timeout_kind == 1 {
                (timeout_scaled.round() as i64).clamp(5, 600)
            } else {
                77
            };
            assert_eq!(merged["timeout_seconds"], json!(exp_timeout), "timeout_kind={timeout_kind}");
            let exp_fb = fallback_kind != 2;
            assert_eq!(merged["fallback_to_local"], json!(exp_fb));
            if ms_kind == 1 {
                assert_eq!(merged["model_settings"], json!({"m": 2}));
            } else {
                assert_eq!(merged["model_settings"], json!({"keep": 1}));
            }
            assert_eq!(merged["custom_unknown"], json!("keepme"));
            assert_eq!(merged["provider"], json!("generic"));
        }

        #[test]
        fn prop_mask_clamp_timeout_and_auth_headers(
            api_kind in 0..5usize,
            secret_num in 0..1_000_000i64,
            clamp_kind in 0..3usize,
            clamp_scaled in prop_scaled(-100000, 100000, 100.0),
            clamp_default in -1000i64..1000,
            token_tok in prop_token(vec!["secret123", "", "  ", "a\nb", "a\rb", " tok ", "a\tb"]),
            header_tok in prop_token(vec!["Authorization", "", " X-Key ", "X\nBad", "X\rBad", "X-Custom"]),
            prefix_tok in prop_token(vec!["Bearer", "", " Token ", "Bad\nPrefix", "Token"]),
            ext_kind in 0..3usize,
        ) {
            // mask_external_settings
            let secret = format!("SECRET-{secret_num}-XYZ");
            let ext_value = match (ext_kind, api_kind) {
                (2, _) => json!(42),
                (_, 0) => json!({"api_key": secret.clone(), "note": "keepme"}),
                (_, 1) => json!({"api_key": "   ", "note": "keepme"}),
                (_, 2) => json!({"api_key": "", "note": "keepme"}),
                (_, 3) => json!({"api_key": 42, "note": "keepme"}),
                _ => json!({"note": "keepme"}),
            };
            let masked = mask_external_settings(&ext_value);
            let has = ext_kind != 2 && api_kind == 0;
            assert_eq!(masked["api_key"], json!(if has { "***" } else { "" }), "api_kind={api_kind} ext_kind={ext_kind}");
            assert_eq!(masked["has_api_key"], json!(has));
            if ext_kind != 2 {
                assert_eq!(masked["note"], json!("keepme"));
            }
            assert!(!masked.to_string().contains(&secret), "secret leaked: {masked}");

            // clamp_external_timeout
            let clamp_value = match clamp_kind {
                0 => json!(clamp_scaled),
                1 => json!("30"),
                _ => json!(true),
            };
            let exp_clamp = if clamp_kind == 0 {
                (clamp_scaled.round() as i64).clamp(5, 600)
            } else {
                clamp_default.clamp(5, 600)
            };
            assert_eq!(clamp_external_timeout(Some(&clamp_value), clamp_default), exp_clamp);
            assert_eq!(clamp_external_timeout(None, clamp_default), clamp_default.clamp(5, 600));

            // build_auth_headers (header-injection guard)
            let result = build_auth_headers(token_tok, header_tok, prefix_tok);
            let token_trim = token_tok.trim();
            let header_trim = header_tok.trim();
            let prefix_trim = prefix_tok.trim();
            if token_trim.is_empty() {
                assert_eq!(result.unwrap(), Vec::<(String, String)>::new());
            } else if header_trim.contains(['\r', '\n']) || token_trim.contains(['\r', '\n']) || prefix_trim.contains(['\r', '\n']) {
                let e = result.unwrap_err();
                assert!(matches!(e, ExternalError::Config(_)));
                assert_eq!(e.http_status(), 400);
            } else {
                let headers = result.unwrap();
                let exp_name = if header_trim.is_empty() { "Authorization".to_string() } else { header_trim.to_string() };
                let exp_value = if prefix_trim.is_empty() {
                    token_trim.to_string()
                } else {
                    format!("{prefix_trim} {token_trim}")
                };
                assert_eq!(headers, vec![(exp_name, exp_value)]);
            }
        }

        #[test]
        fn prop_parse_external_score_map(
            entries in prop::collection::vec(
                (
                    prop_text(vec!['a', 'b', ' ', '_', 'é'], 6),
                    -500i64..2000,
                    any::<bool>(),
                ),
                1..=5usize,
            ),
        ) {
            let mut obj = Map::new();
            let mut expected: Vec<(String, f64)> = Vec::new();
            for (i, (suffix, score_scaled, as_string)) in entries.iter().enumerate() {
                let key = format!("tag{i} {suffix}");
                let score = *score_scaled as f64 / 1000.0;
                let name = key.split_whitespace().collect::<Vec<_>>().join("_");
                if *as_string {
                    obj.insert(key, json!(format!("{score:.3}")));
                } else {
                    obj.insert(key, json!(score));
                }
                expected.push((name, score));
            }
            let (items, has, fmt) = parse_external_response(&Value::Object(obj)).unwrap();
            assert_eq!(fmt, "score_map");
            assert!(has);
            assert_eq!(items.len(), expected.len());
            for (item, (exp_name, exp_score)) in items.iter().zip(&expected) {
                assert_eq!(item.name, *exp_name);
                prop_close(item.confidence.unwrap(), *exp_score);
                assert_eq!(item.category, None);
                assert!(!item.name.chars().any(|c| c.is_whitespace()));
            }
        }

        #[test]
        fn prop_parse_external_categorized_shapes(
            entries in prop::collection::vec(
                (
                    prop_text(vec!['a', 'b', ' ', '_'], 6),
                    -500i64..2000,
                    any::<bool>(),
                ),
                1..=5usize,
            ),
            cat_tok in prop_token(vec!["general", "character", "4", "series", "rating", "artist"]),
            dict_mode in any::<bool>(),
        ) {
            let exp_cat = normalize_ext_category(Some(&json!(cat_tok))).unwrap();
            let payload = if dict_mode {
                let mut inner = Map::new();
                let mut expected: Vec<(String, f64)> = Vec::new();
                for (i, (suffix, score_scaled, _)) in entries.iter().enumerate() {
                    let key = format!("t{i} {suffix}");
                    let score = *score_scaled as f64 / 1000.0;
                    inner.insert(key.clone(), json!(score));
                    expected.push((key.split_whitespace().collect::<Vec<_>>().join("_"), score));
                }
                let p = json!({cat_tok: inner});
                let (items, has, fmt) = parse_external_response(&p).unwrap();
                assert_eq!(fmt, "categorized_scores");
                assert!(has);
                assert_eq!(items.len(), expected.len());
                for (item, (en, es)) in items.iter().zip(&expected) {
                    assert_eq!(item.name, *en);
                    assert_eq!(item.category.as_deref(), Some(exp_cat.as_str()));
                    prop_close(item.confidence.unwrap(), *es);
                }
                p
            } else {
                let mut arr: Vec<Value> = Vec::new();
                let mut expected_names: Vec<String> = Vec::new();
                let mut any_scores = false;
                for (i, (suffix, score_scaled, is_object)) in entries.iter().enumerate() {
                    let raw = format!("t{i} {suffix}");
                    expected_names.push(raw.split_whitespace().collect::<Vec<_>>().join("_"));
                    if *is_object {
                        any_scores = true;
                        arr.push(json!({"name": raw, "confidence": *score_scaled as f64 / 1000.0}));
                    } else {
                        arr.push(json!(raw));
                    }
                }
                let p = json!({cat_tok: arr});
                let (items, has, fmt) = parse_external_response(&p).unwrap();
                assert_eq!(fmt, if any_scores { "categorized_scores" } else { "categorized_lists" });
                assert_eq!(has, any_scores);
                assert_eq!(items.len(), expected_names.len());
                for (item, en) in items.iter().zip(&expected_names) {
                    assert_eq!(item.name, *en);
                    assert_eq!(item.category.as_deref(), Some(exp_cat.as_str()));
                }
                p
            };
            let _ = payload;
        }

        #[test]
        fn prop_parse_external_object_list_envelopes(
            mids in prop::collection::vec(prop_text(vec!['a', 'b', ' ', '_'], 6), 5usize),
            n_items in 1..=5usize,
            name_key in prop_token(vec!["name", "tag", "label", "text"]),
            score_key in prop_token(vec!["confidence", "score", "prob", "probability", "weight"]),
            cat_mode in 0..3usize,
            envelope in 0..4usize,
            include_score_mask in prop::collection::vec(any::<bool>(), 5usize),
        ) {
            let mut arr: Vec<Value> = Vec::new();
            let mut expected: Vec<(String, Option<String>, Option<f64>)> = Vec::new();
            for i in 0..n_items {
                let raw_name = if cat_mode == 2 {
                    format!("rating:tag{i} {}", mids[i])
                } else {
                    format!("tag{i} {}", mids[i])
                };
                let norm = raw_name.split_whitespace().collect::<Vec<_>>().join("_");
                let mut obj = Map::new();
                obj.insert(name_key.to_string(), json!(raw_name));
                let include_score = include_score_mask[i];
                let score = (i as f64 + 0.25) / 2.0;
                if include_score {
                    obj.insert(score_key.to_string(), json!(score));
                }
                let exp_cat: Option<String> = match cat_mode {
                    1 => {
                        obj.insert("category".into(), json!("character"));
                        Some("character".into())
                    }
                    2 => Some("rating".into()),
                    _ => None,
                };
                expected.push((norm, exp_cat, if include_score { Some(score) } else { None }));
                arr.push(Value::Object(obj));
            }
            let any_scores = expected.iter().any(|e| e.2.is_some());
            let payload = match envelope {
                0 => Value::Array(arr),
                1 => json!({"tags": arr}),
                2 => json!({"data": arr}),
                _ => Value::String(Value::Array(arr).to_string()),
            };
            let (items, has, fmt) = parse_external_response(&payload).unwrap_or_else(|e| panic!("parse failed: {e} payload={payload}"));
            assert_eq!(fmt, "object_list", "payload={payload}");
            assert_eq!(has, any_scores);
            assert_eq!(items.len(), expected.len());
            for (item, (en, ec, es)) in items.iter().zip(&expected) {
                assert_eq!(item.name, *en);
                assert_eq!(&item.category, ec);
                match (item.confidence, es) {
                    (Some(g), Some(e)) => prop_close(g, *e),
                    (None, None) => {}
                    other => panic!("confidence mismatch {other:?} vs {es:?}"),
                }
            }
        }

        #[test]
        fn prop_parse_external_string_and_delimited_shapes(
            cores in prop::collection::vec(prop_text(vec!['a', 'b', '_', 'é'], 6), 6usize),
            n_items in 0..=5usize,
            rating_pos in 0..7usize,
            sep_tok in prop_token(vec![",", "; ", "\n", " "]),
            mode in 0..2usize,
            extra_empty in any::<bool>(),
        ) {
            let mut raw_entries: Vec<String> = Vec::new();
            let mut expected: Vec<(String, Option<String>)> = Vec::new();
            for (i, core) in cores.iter().take(n_items).enumerate() {
                let entry = if mode == 0 {
                    format!("pre{i} {core}")
                } else {
                    format!("pre{i}_{core}")
                };
                let entry = if i == rating_pos { format!("rating:{entry}") } else { entry };
                let norm = entry.split_whitespace().collect::<Vec<_>>().join("_");
                if !norm.is_empty() {
                    let cat = if norm.to_lowercase().starts_with("rating:") {
                        Some("rating".to_string())
                    } else {
                        None
                    };
                    expected.push((norm, cat));
                }
                raw_entries.push(entry);
            }
            if extra_empty && mode == 0 {
                raw_entries.push(String::new());
            }
            let (payload, exp_fmt) = if mode == 0 {
                (json!(raw_entries), "tag_list")
            } else {
                (json!(raw_entries.join(sep_tok)), "delimited_string")
            };
            let (items, has, fmt) = parse_external_response(&payload).unwrap();
            assert_eq!(fmt, exp_fmt, "payload={payload}");
            assert!(!has);
            assert_eq!(items.len(), expected.len(), "payload={payload}");
            for (item, (en, ec)) in items.iter().zip(&expected) {
                assert_eq!(item.name, *en);
                assert_eq!(&item.category, ec);
                assert_eq!(item.confidence, None);
            }
        }

        #[test]
        fn prop_normalize_ext_name_and_category(
            text in prop_text(vec!['a', 'b', ' ', '\t', '\n', '_', 'é', '-'], 24),
            cat_kind in 0..6usize,
            cat_code in -2i64..12,
            cat_tok in prop_token(vec!["general", "GENERAL", "0", "artist", "1", "copyright", "3", "character", "4", "meta", "5", "rating", "9", "bogus", ""]),
        ) {
            let got_name = normalize_ext_tag_name(&text);
            let expected_name = text.split_whitespace().collect::<Vec<_>>().join("_");
            assert_eq!(got_name, expected_name, "text={text:?}");
            assert!(!got_name.chars().any(|c| c.is_whitespace()));
            assert_eq!(normalize_ext_tag_name(&got_name), got_name);

            let (value, expected_cat): (Option<Value>, Option<&str>) = match cat_kind {
                0 => (Some(json!(cat_tok)), match cat_tok.trim().to_lowercase().as_str() {
                    "0" | "general" => Some("general"),
                    "1" | "artist" => Some("artist"),
                    "3" | "copyright" => Some("copyright"),
                    "4" | "character" => Some("character"),
                    "5" | "meta" => Some("meta"),
                    "9" | "rating" => Some("rating"),
                    _ => None,
                }),
                1 => (Some(json!(cat_code)), match cat_code {
                    0 => Some("general"),
                    1 => Some("artist"),
                    3 => Some("copyright"),
                    4 => Some("character"),
                    5 => Some("meta"),
                    9 => Some("rating"),
                    _ => None,
                }),
                2 => (Some(json!(true)), None),
                3 => (Some(Value::Null), None),
                4 => (None, None),
                _ => (Some(json!([cat_code])), None),
            };
            assert_eq!(normalize_ext_category(value.as_ref()), expected_cat.map(|s| s.to_string()));
        }

        #[test]
        fn prop_filter_external_frame_tags(
            items_in in prop::collection::vec(
                (
                    prop_token(vec!["alpha", "Alpha", "beta", "", "gamma_delta", "é_tag"]),
                    prop::option::of(prop_token(vec!["general", "character", "rating", "Character", "bogus"])),
                    prop::option::of(prop_score_f64()),
                ),
                0..=8usize,
            ),
            has_scores in any::<bool>(),
            gen_thr in prop_score_f64(),
            char_thr in prop_score_f64(),
        ) {
            let items: Vec<RawExternalTag> = items_in
                .iter()
                .map(|(name, cat, conf)| RawExternalTag {
                    name: name.to_string(),
                    category: cat.map(|c| c.to_string()),
                    confidence: *conf,
                    rating: Some("safe".into()),
                })
                .collect();
            let got = filter_frame_tags(&items, has_scores, gen_thr, char_thr);
            // Oracle: first-occurrence order, (lower-name, category) dedup keeping max.
            let mut exp: Vec<(String, String, f64)> = Vec::new();
            for item in &items {
                if item.name.is_empty() { continue; }
                let category = item.category.clone().unwrap_or_else(|| "general".into());
                let conf = if has_scores {
                    let Some(c) = item.confidence else { continue };
                    if category == "character" && c < char_thr { continue; }
                    if category == "rating" && c <= 0.5 { continue; }
                    if category != "character" && category != "rating" && c < gen_thr { continue; }
                    c
                } else {
                    item.confidence.unwrap_or(1.0)
                };
                if let Some(existing) = exp.iter_mut().find(|e| e.0 == item.name.to_lowercase() && e.1 == category) {
                    if conf > existing.2 { existing.2 = conf; }
                } else {
                    exp.push((item.name.to_lowercase(), category, conf));
                }
            }
            assert_eq!(got.len(), exp.len(), "items={items_in:?} has={has_scores} gen={gen_thr} char={char_thr}");
            for (g, e) in got.iter().zip(&exp) {
                assert_eq!(g.name.to_lowercase(), e.0);
                assert_eq!(g.category, e.1);
                prop_close(g.confidence, e.2);
                assert_eq!(g.rating, "safe");
            }
        }

        #[test]
        fn prop_aggregate_external_frame_tags(
            presence in prop::collection::vec(prop::collection::vec(any::<bool>(), 5usize), 4usize),
            scores_in in prop::collection::vec(prop::collection::vec(prop_score_f64(), 5usize), 4usize),
            frame_count in 1..=4usize,
            gen_thr in prop_score_f64(),
            char_thr in prop_score_f64(),
            consistency in prop_scaled(0, 1000, 1000.0),
            hide_rating in any::<bool>(),
            chars_first in any::<bool>(),
        ) {
            let universe: [(&str, &str); 5] = [
                ("alpha", "general"),
                ("beta", "character"),
                ("gamma", "artist"),
                ("rating:explicit", "rating"),
                ("rating:general", "rating"),
            ];
            let mut frames: Vec<Vec<PredictedTag>> = Vec::new();
            for f in 0..frame_count {
                let mut tags = Vec::new();
                for i in 0..5 {
                    if presence[f][i] {
                        tags.push(PredictedTag::new(universe[i].0, universe[i].1, scores_in[f][i]));
                    }
                }
                frames.push(tags);
            }
            let got = aggregate_external_frame_tags(&frames, gen_thr, char_thr, consistency, hide_rating, chars_first);
            // Oracle over the actual frame lists.
            let min_hits = if frame_count == 1 { 1 } else { required_frame_hits(frame_count, consistency) };
            let mut exp: Vec<(String, String, f64)> = Vec::new();
            for (name, cat) in universe.iter() {
                if *cat == "rating" {
                    continue;
                }
                let thr = if *cat == "character" { char_thr } else { gen_thr };
                let scores: Vec<f64> = frames
                    .iter()
                    .filter_map(|fr| fr.iter().find(|t| t.name == *name && t.category == *cat).map(|t| t.confidence))
                    .filter(|c| *c >= thr)
                    .collect();
                let need = if *cat == "character" { 1 } else { min_hits };
                if scores.len() >= need && !scores.is_empty() {
                    exp.push((name.to_string(), cat.to_string(), scores.iter().sum::<f64>() / scores.len() as f64));
                }
            }
            if !hide_rating {
                let mut best: Option<(i64, f64, String, f64)> = None;
                for (name, _) in universe.iter().filter(|(_, c)| *c == "rating") {
                    let scores: Vec<f64> = frames
                        .iter()
                        .filter_map(|fr| fr.iter().find(|t| t.name == *name && t.category == "rating").map(|t| t.confidence))
                        .filter(|c| *c > 0.5)
                        .collect();
                    if scores.is_empty() { continue; }
                    let sev = rating_severity(name).unwrap_or(-1);
                    let peak = scores.iter().copied().fold(f64::NEG_INFINITY, f64::max);
                    let mean = scores.iter().sum::<f64>() / scores.len() as f64;
                    let cand = (sev, peak, name.to_string(), mean);
                    if best.as_ref().map(|b| (cand.0, cand.1) > (b.0, b.1)).unwrap_or(true) {
                        best = Some(cand);
                    }
                }
                if let Some((_, _, name, mean)) = best {
                    exp.push((name, "rating".into(), mean));
                }
            }
            assert_eq!(got.len(), exp.len(), "frames={frames:?} gen={gen_thr} char={char_thr} cons={consistency} hide={hide_rating}");
            assert!(got.iter().filter(|t| t.category == "rating").count() <= 1);
            for g in &got {
                let e = exp.iter().find(|e| e.0 == g.name && e.1 == g.category)
                    .unwrap_or_else(|| panic!("unexpected tag {g:?} exp={exp:?}"));
                prop_close(g.confidence, e.2);
                assert!(!g.name.is_empty());
            }
            if hide_rating {
                assert!(got.iter().all(|t| t.category != "rating"));
            }
            if chars_first {
                prop_assert_category_blocks(&got, &["character", "copyright", "artist", "general", "meta", "rating"]);
            } else {
                prop_assert_descending(&got);
            }
        }

        #[test]
        fn prop_resolve_external_batch_and_frame_side(
            provider_tok in prop_token(vec!["blombooru_tagger", "generic", "danbooru_autotagger", "BLOMBOORU_TAGGER", ""]),
            cfg_kind in 0..5usize,
            batch_int in -10i64..100,
            input_int in -100i64..5000,
        ) {
            let cfg_value: Option<Value> = match cfg_kind {
                0 => None,
                1 => Some(json!({"batch_size": batch_int, "input_size": input_int})),
                2 => Some(json!({"batch_size": 2.5, "input_size": 448.5})),
                3 => Some(json!({"batch_size": "8", "input_size": "448"})),
                _ => Some(json!({"other": 1})),
            };
            let got_batch = resolve_external_batch_size(provider_tok, cfg_value.as_ref());
            let exp_batch = if provider_tok != PROVIDER_BLOMBOORU_TAGGER {
                1
            } else if cfg_kind == 1 {
                batch_int.clamp(1, 32) as usize
            } else {
                8
            };
            assert_eq!(got_batch, exp_batch, "provider={provider_tok} kind={cfg_kind}");
            let got_side = resolve_external_frame_max_side(cfg_value.as_ref());
            let exp_side = if cfg_kind == 1 {
                (input_int.max(0) as usize).max(768)
            } else {
                768
            };
            assert_eq!(got_side, exp_side);
            assert!(got_side >= 768);
        }
    }

    proptest! {
        #![proptest_config(ProptestConfig::with_cases(48))]

        #[test]
        fn prop_target_frame_count_curve_and_monotonicity(
            dur_scaled in -100i64..36000,
            dur_delta in 0..5000i64,
            dur_mode in 0..5usize,
            max_frames in 0..40usize,
            max_delta in 0..10usize,
        ) {
            let capped_max = max_frames.clamp(1, 32);
            let dur_opt: Option<f64> = match dur_mode {
                0 => None,
                1 => Some(dur_scaled as f64 / 10.0),
                2 => Some(f64::NAN),
                3 => Some(f64::INFINITY),
                _ => Some(f64::NEG_INFINITY),
            };
            let got = target_frame_count(dur_opt, max_frames);
            assert!((1..=capped_max).contains(&got), "got={got} max={capped_max}");
            match dur_mode {
                0 => assert_eq!(got, 1),
                2 => assert_eq!(got, 1),
                3 => assert_eq!(got, capped_max),
                4 => assert_eq!(got, 1),
                _ => assert_eq!(got, target_frame_count(Some(dur_scaled as f64 / 10.0), max_frames)),
            }
            // Monotone in duration (finite pair) and in max_frames.
            let a = dur_scaled as f64 / 10.0;
            let b = a + dur_delta as f64 / 10.0;
            assert!(target_frame_count(Some(a), max_frames) <= target_frame_count(Some(b), max_frames));
            assert!(target_frame_count(Some(a), max_frames) <= target_frame_count(Some(a), max_frames + max_delta));
            if let Some(d) = dur_opt.filter(|d| d.is_finite()) {
                let _ = d;
            }
            // Branch spot-checks along the curve.
            assert_eq!(target_frame_count(None, 32), 1);
            assert_eq!(target_frame_count(Some(0.0), 32), 1);
            assert_eq!(target_frame_count(Some(-5.0), 32), 1);
            assert_eq!(target_frame_count(Some(10.0), 32), 4);
            assert_eq!(target_frame_count(Some(60.0), 32), 8);
        }

        #[test]
        fn prop_adaptive_batch_size_and_oom_halving(
            current in -10i64..1000,
            max_batch in -5i64..128,
            oom in any::<bool>(),
            fixed_one in any::<bool>(),
            grow_max in 1..=64i64,
            chunk_len in 0..10000usize,
            grow_oom in any::<bool>(),
        ) {
            let got = next_adaptive_batch_size(current, max_batch, oom, fixed_one);
            let expected = if fixed_one || max_batch <= 1 {
                1
            } else {
                let cur = current.max(1);
                if oom { (cur + 1).min(max_batch) } else { (cur * 2).min(max_batch) }
            };
            assert_eq!(got, expected, "cur={current} max={max_batch} oom={oom} fixed={fixed_one}");
            if !fixed_one && max_batch > 1 {
                assert!((1..=max_batch).contains(&got));
            } else {
                assert_eq!(got, 1);
            }
            // Repeated progression reaches the cap monotonically.
            let mut cur: i64 = 1;
            let mut prev: i64 = 0;
            for _ in 0..70 {
                cur = next_adaptive_batch_size(cur, grow_max, grow_oom, false);
                assert!(cur >= prev && cur <= grow_max.max(1));
                prev = cur;
                if cur >= grow_max {
                    break;
                }
            }
            assert_eq!(cur, grow_max, "progression stuck: max={grow_max} oom={grow_oom}");
            // OOM retry halves, never below 1, and strictly shrinks above 1.
            let halved = oom_retry_batch_size(chunk_len);
            assert_eq!(halved, (chunk_len / 2).max(1));
            if chunk_len >= 2 {
                assert!(halved < chunk_len);
            }
            let mut n = chunk_len;
            for _ in 0..40 {
                n = oom_retry_batch_size(n);
                if n == 1 { break; }
            }
            assert_eq!(n, 1, "halving did not reach 1 from {chunk_len}");
        }

        #[test]
        fn prop_checkpoint_remaining_timestamps(
            sampled in prop::collection::vec(prop_scaled(-200, 200, 2.0), 0..=8usize),
            mode in 0..4usize,
            done in 0..12usize,
        ) {
            let checkpoint: Vec<f64> = match mode {
                0 => sampled.clone(),
                1 => {
                    if sampled.is_empty() {
                        vec![999.0]
                    } else {
                        let mut c = sampled.clone();
                        c[0] += 999.0;
                        c
                    }
                }
                2 => {
                    if sampled.is_empty() {
                        sampled.clone()
                    } else {
                        sampled[..sampled.len() - 1].to_vec()
                    }
                }
                _ => {
                    let mut c = sampled.clone();
                    c.push(999.0);
                    c
                }
            };
            let aligned = checkpoint.len() == sampled.len()
                && checkpoint.iter().zip(sampled.iter()).all(|(a, b)| a == b);
            let expected = if aligned && done <= sampled.len() {
                Some(sampled[done..].to_vec())
            } else {
                None
            };
            assert_eq!(checkpoint_remaining_timestamps(&sampled, &checkpoint, done), expected);
        }

        #[test]
        fn prop_local_checkpoint_npz_roundtrip_and_corruption(
            timestamps in prop::collection::vec(prop_scaled(-200, 200, 4.0), 1..=6usize),
            rows_param in 0..=8usize,
            cols_param in 0..=6usize,
            flat48 in prop::collection::vec(prop_score_f32(), 48usize),
            media_id in -1000i64..1000,
            garbage in prop::collection::vec(any::<u8>(), 0..=32usize),
        ) {
            let dir = prop_temp_dir("npz");
            let mid = media_id as i32;
            let scores: Vec<Vec<f32>> = (0..rows_param)
                .map(|r| flat48[r * cols_param..r * cols_param + cols_param].to_vec())
                .collect();
            save_local_frame_checkpoint(&dir, mid, &timestamps, &scores);
            let loaded = load_local_frame_checkpoint(&dir, mid);
            if rows_param > timestamps.len() {
                assert!(loaded.is_none(), "rows={rows_param} ts={} must be rejected", timestamps.len());
            } else {
                let (ts, sc) = loaded.expect("valid checkpoint must load");
                assert_eq!(ts, timestamps);
                assert_eq!(sc, scores);
                assert!(matches!(load_frame_checkpoint_for_mode(&dir, mid, false), Some(FrameCheckpoint::Local { .. })));
                assert!(load_frame_checkpoint_for_mode(&dir, mid, true).is_none());
            }
            assert!(load_local_frame_checkpoint(&dir, mid + 1).is_none());
            // Corrupt contents never panic and never load.
            std::fs::write(dir.join(format!("{mid}.npz")), &garbage).unwrap();
            assert!(load_local_frame_checkpoint(&dir, mid).is_none());
            let _ = std::fs::remove_dir_all(&dir);
        }

        #[test]
        fn prop_external_checkpoint_json_roundtrip_and_corruption(
            timestamps in prop::collection::vec(prop_scaled(-200, 200, 4.0), 1..=5usize),
            frames_in in prop::collection::vec(
                prop::collection::vec(
                    (
                        prop_text(vec!['a', ' ', 'é', '_'], 8),
                        prop_token(vec!["general", "character", "rating", "bogus"]),
                        prop_score_f64(),
                        prop_token(vec!["none", "safe", ""]),
                    ),
                    0..=3usize,
                ),
                0..=5usize,
            ),
            media_id in -1000i64..1000,
            corrupt_mode in 0..4usize,
        ) {
            let dir = prop_temp_dir("extckpt");
            let mid = media_id as i32;
            let frame_tags: Vec<Vec<PredictedTag>> = frames_in
                .iter()
                .map(|fr| {
                    fr.iter()
                        .map(|(name, cat, conf, rating)| PredictedTag {
                            name: name.clone(),
                            category: cat.to_string(),
                            confidence: *conf,
                            rating: rating.to_string(),
                        })
                        .collect()
                })
                .collect();
            save_external_frame_checkpoint(&dir, mid, &timestamps, &frame_tags);
            let loaded = load_external_frame_checkpoint(&dir, mid).expect("external checkpoint loads");
            assert_eq!(loaded.timestamps, timestamps);
            assert_eq!(loaded.frame_tags.len(), frame_tags.len());
            for (got_frame, exp_frame) in loaded.frame_tags.iter().zip(&frame_tags) {
                assert_eq!(got_frame.len(), exp_frame.len());
                for (g, e) in got_frame.iter().zip(exp_frame) {
                    assert_eq!(g.name, e.name);
                    assert_eq!(g.category, e.category);
                    prop_close(g.confidence, e.confidence);
                    assert_eq!(g.rating, e.rating);
                }
            }
            assert!(matches!(load_frame_checkpoint_for_mode(&dir, mid, true), Some(FrameCheckpoint::External(_))));
            assert!(load_frame_checkpoint_for_mode(&dir, mid, false).is_none());
            assert!(load_external_frame_checkpoint(&dir, mid + 1).is_none());
            // Deletion clears both modes.
            delete_frame_checkpoint(&dir, mid);
            assert!(load_external_frame_checkpoint(&dir, mid).is_none());
            assert!(load_local_frame_checkpoint(&dir, mid).is_none());
            // Corrupt payloads never panic and never load.
            let corrupt = ["not json", "{\"timestamps\":\"x\"}", "[]", "{\"frame_tags\":[]}"][corrupt_mode];
            std::fs::write(dir.join(format!("{mid}.json")), corrupt).unwrap();
            assert!(load_external_frame_checkpoint(&dir, mid).is_none());
            let _ = std::fs::remove_dir_all(&dir);
        }

        #[test]
        fn prop_stream_snapshot_excludes_completed(
            base_id in 0..10000i32,
            n_ids in 1..=6usize,
            local_lens in prop::collection::vec(0..=4usize, 6usize),
            ext_lens in prop::collection::vec(0..=4usize, 6usize),
            completed_mask in prop::collection::vec(any::<bool>(), 6usize),
            error_mask in prop::collection::vec(any::<bool>(), 6usize),
        ) {
            let ids: Vec<i32> = (0..n_ids).map(|i| base_id + i as i32).collect();
            let sid = register_foreground_stream(&ids, json!({}));
            for (i, mid) in ids.iter().enumerate() {
                let ts: Vec<f64> = (0..local_lens[i]).map(|k| k as f64 + 0.5).collect();
                stream_update_local_checkpoint(&sid, *mid, &ts, &[vec![0.9f32]]);
                let ets: Vec<f64> = (0..ext_lens[i]).map(|k| k as f64 + 0.25).collect();
                stream_update_external_checkpoint(
                    &sid, *mid, &ets,
                    &[vec![PredictedTag::new("a", "general", 0.8)]],
                );
            }
            for (i, mid) in ids.iter().enumerate() {
                if completed_mask[i] {
                    if error_mask[i] {
                        stream_record_error(&sid, *mid, "boom");
                    } else {
                        stream_record_result(&sid, *mid, &[PredictedTag::new("a b", "general", 0.9)], true);
                    }
                }
            }
            let (results, local, external) = stream_snapshot_for_promotion(&sid).expect("stream exists");
            let result_ids: HashSet<i32> = results
                .iter()
                .filter_map(|r| r.get("media_id").and_then(Value::as_i64).map(|n| n as i32))
                .collect();
            let exp_completed: HashSet<i32> = ids
                .iter()
                .enumerate()
                .filter(|(i, _)| completed_mask[*i])
                .map(|(_, id)| *id)
                .collect();
            assert_eq!(result_ids, exp_completed);
            for (i, mid) in ids.iter().enumerate() {
                assert_eq!(local.contains_key(mid), local_lens[i] > 1 && !completed_mask[i], "local id={mid}");
                assert_eq!(external.contains_key(mid), ext_lens[i] > 1 && !completed_mask[i], "ext id={mid}");
                if local.contains_key(mid) {
                    assert_eq!(local[mid].0.len(), local_lens[i]);
                }
                if external.contains_key(mid) {
                    assert_eq!(external[mid].0.len(), ext_lens[i]);
                }
            }
            assert!(stream_snapshot_for_promotion(&format!("unknown-{}", random_hex(8))).is_none());
            assert!(!stream_is_promoted(&sid));
            unregister_foreground_stream(&sid);
            assert!(stream_snapshot_for_promotion(&sid).is_none());
        }

        #[test]
        fn prop_downloaded_file_verification(
            content in prop::collection::vec(any::<u8>(), 0..=64usize),
            meta_mode in 0..8usize,
            size_delta in -2i64..3,
        ) {
            use sha2::Digest as _;
            let dir = prop_temp_dir("hfverify");
            let path = dir.join("model.onnx");
            std::fs::write(&path, &content).unwrap();
            let actual_sha = sha256_file(&path).unwrap();
            // sha256_file agrees with a directly computed digest.
            let digest = hex::encode(Sha256::digest(&content));
            assert_eq!(actual_sha, digest);
            assert!(is_sha256_hex(&actual_sha));
            let wrong_sha = {
                let mut s = actual_sha.clone();
                let first = s.remove(0);
                let replacement = if first == '0' { '1' } else { '0' };
                format!("{replacement}{s}")
            };
            // (meta, expected_sha256, effective want-hash for the oracle)
            let (meta, expected_sha, want): (Option<HfFileMeta>, Option<String>, Option<String>) = match meta_mode {
                0 => (None, None, None),
                1 => (Some(HfFileMeta { size: Some(content.len() as u64), sha256: Some(actual_sha.clone()) }), None, Some(actual_sha.clone())),
                2 => {
                    let sz = (content.len() as i64 + size_delta).max(0) as u64;
                    (Some(HfFileMeta { size: Some(sz), sha256: Some(actual_sha.clone()) }), None, Some(actual_sha.clone()))
                }
                3 => (Some(HfFileMeta { size: Some(content.len() as u64), sha256: Some(wrong_sha.clone()) }), None, Some(wrong_sha.clone())),
                4 => (Some(HfFileMeta { size: Some(content.len() as u64), sha256: None }), Some(actual_sha.to_uppercase()), Some(actual_sha.clone())),
                5 => (None, Some("xyz-not-hex".into()), None),
                6 => (Some(HfFileMeta { size: Some(content.len() as u64), sha256: Some("ZZZ-not-hex".into()) }), None, Some("ZZZ-not-hex".into())),
                _ => (Some(HfFileMeta { size: Some(content.len() as u64 + 1), sha256: Some(actual_sha.clone()) }), None, Some(actual_sha.clone())),
            };
            let size_ok = meta.as_ref().and_then(|m| m.size).map(|sz| sz == content.len() as u64).unwrap_or(true);
            let hash_ok = want.as_ref().map(|w| w.to_lowercase() == actual_sha).unwrap_or(true);
            let expected_ok = !content.is_empty() && size_ok && hash_ok;
            assert_eq!(
                check_downloaded_file(&path, meta.as_ref(), expected_sha.as_deref()).is_ok(),
                expected_ok,
                "mode={meta_mode} len={} delta={size_delta} meta={meta:?}",
                content.len()
            );
            // Missing files never verify.
            assert!(check_downloaded_file(&dir.join("missing.onnx"), None, None).is_err());
            let _ = std::fs::remove_dir_all(&dir);
        }

        #[test]
        fn prop_hf_tree_entries_and_blob_names(
            entries_in in prop::collection::vec(
                (
                    0..3usize,          // entry size kind
                    0..3usize,          // lfs size kind
                    0..6usize,          // sha kind
                    0..1000i64,         // entry size value
                    0..1000i64,         // lfs size value
                    prop::collection::vec(
                        prop_token(vec!["0", "1", "a", "f", "A", "F", "9"]),
                        64usize,
                    ),
                ),
                0..=5usize,
            ),
            wrap_mode in 0..2usize,
            blob_sha_kind in 0..4usize,
            blob_sha_chars in prop::collection::vec(
                prop_token(vec!["0", "a", "F", "9", "z"]),
                64usize,
            ),
            etag_text in prop_text(vec!['a', '1', '/', '"', '.', '-', '_', '\\', ' '], 24),
        ) {
            // parse_hf_tree_entries
            let mut arr: Vec<Value> = Vec::new();
            let mut expected: HashMap<String, HfFileMeta> = HashMap::new();
            for (i, (entry_kind, lfs_kind, sha_kind, entry_sz, lfs_sz, sha_chars)) in entries_in.iter().enumerate() {
                let path_s = format!("file{i}.bin");
                let sha_text: String = sha_chars.iter().copied().collect::<String>().replace('z', "g");
                let (sha_field, exp_sha): (Option<String>, Option<String>) = match sha_kind {
                    1 => (Some(sha_text.clone()), Some(sha_text.to_lowercase())),
                    2 => (Some(sha_text.to_uppercase()), Some(sha_text.to_lowercase())),
                    3 => (Some("abc".into()), None),
                    4 => (Some("z".repeat(64)), None),
                    5 => (Some(format!("  {sha_text}  ")), Some(sha_text.to_lowercase())),
                    _ => (None, None),
                };
                let mut entry = json!({"path": path_s});
                if *entry_kind == 1 {
                    entry["size"] = json!(*entry_sz as u64);
                }
                let mut lfs = Map::new();
                if *lfs_kind == 1 {
                    lfs.insert("size".into(), json!(*lfs_sz as u64));
                }
                if let Some(s) = &sha_field {
                    lfs.insert("sha256".into(), json!(s));
                }
                if !lfs.is_empty() {
                    entry["lfs"] = Value::Object(lfs);
                }
                let exp_size = if *lfs_kind == 1 {
                    Some(*lfs_sz as u64)
                } else if *entry_kind == 1 {
                    Some(*entry_sz as u64)
                } else {
                    None
                };
                expected.insert(path_s, HfFileMeta { size: exp_size, sha256: exp_sha });
                arr.push(entry);
            }
            let payload = if wrap_mode == 0 { Value::Array(arr) } else { json!({"files": arr}) };
            let got = parse_hf_tree_entries(&payload);
            if wrap_mode == 0 {
                assert_eq!(got, expected);
            } else {
                assert!(got.is_empty());
            }
            assert!(parse_hf_tree_entries(&json!("nope")).is_empty());
            assert!(parse_hf_tree_entries(&Value::Null).is_empty());

            // blob_name_for: valid SHA wins; else sanitized etag; else random hex.
            let sha_text: String = blob_sha_chars.iter().copied().collect::<String>().replace('z', "0");
            let (sha_arg, sha_valid): (Option<String>, bool) = match blob_sha_kind {
                1 => (Some(sha_text.clone()), true),
                2 => (Some(sha_text.to_uppercase()), true),
                3 => (Some("short".into()), false),
                _ => (None, false),
            };
            let blob = blob_name_for(sha_arg.as_deref(), Some(&etag_text));
            assert!(!blob.contains(['/', '\\']), "blob={blob:?}");
            assert!(blob != "." && blob != "..", "blob={blob:?}");
            assert!(blob.len() <= 128, "blob len={}", blob.len());
            if sha_valid {
                assert_eq!(blob, sha_text.to_lowercase());
            } else {
                let cleaned: String = etag_text
                    .trim()
                    .trim_matches('"')
                    .trim_start_matches(['.', '-', '_'])
                    .chars()
                    .filter(|c| c.is_ascii_alphanumeric() || *c == '-' || *c == '_' || *c == '.')
                    .take(128)
                    .collect();
                let cleaned = cleaned.trim_end_matches(['.', '-', '_']).to_string();
                if cleaned.is_empty() {
                    assert_eq!(blob.len(), 64, "etag={etag_text:?} blob={blob:?}");
                    assert!(blob.chars().all(|c| c.is_ascii_hexdigit() && !c.is_ascii_uppercase()), "blob={blob:?}");
                } else {
                    assert_eq!(blob, cleaned, "etag={etag_text:?}");
                }
            }
        }

        #[test]
        fn prop_strict_model_downloaded_layouts(
            model_idx in 0..AVAILABLE_MODELS.len(),
            mode in 0..3usize,
            omit_pos in 0..3usize,
            layout_kind in 0..3usize,
        ) {
            let root = prop_temp_dir("models");
            let models_dir = root.join("models");
            std::fs::create_dir_all(&models_dir).unwrap();
            let ctx = TaggerCtx {
                models_dir: models_dir.clone(),
                custom_models_dir: root.join("custom_models"),
                data_dir: root.clone(),
            };
            let (model_name, repo_id) = AVAILABLE_MODELS[model_idx];
            // Bare files at the models root must never count for any model.
            std::fs::write(models_dir.join("model.onnx"), b"x").unwrap();
            std::fs::write(models_dir.join("selected_tags.csv"), b"x").unwrap();
            for (other, _) in AVAILABLE_MODELS {
                assert!(!is_model_downloaded(&ctx, other), "bare root counted for {other}");
            }
            let (files, _mf, _lf) = repo_files(repo_id);
            let repo_dashed = repo_id.replace('/', "--");
            let base_dir = match layout_kind {
                0 => models_dir.join(format!("models--{repo_dashed}")).join("snapshots").join("commit1"),
                1 => models_dir.join(format!("models--{repo_dashed}")),
                _ => models_dir.join(&repo_dashed),
            };
            std::fs::create_dir_all(&base_dir).unwrap();
            let mut written: Vec<bool> = Vec::new();
            for (idx, f) in files.iter().enumerate() {
                let omit = mode == 1 && idx == omit_pos;
                let empty = mode == 2 && idx == omit_pos;
                written.push(!omit && !empty);
                if !omit {
                    let data: &[u8] = if empty { b"" } else { b"x" };
                    std::fs::write(base_dir.join(f), data).unwrap();
                }
            }
            let effective_complete = !(mode != 0 && omit_pos < files.len());
            assert_eq!(is_model_downloaded(&ctx, model_name), effective_complete, "model={model_name} mode={mode} omit={omit_pos} layout={layout_kind} files={files:?}");
            assert_eq!(repo_downloaded(&models_dir, repo_id), effective_complete);
            for (other, _) in AVAILABLE_MODELS {
                if *other != model_name {
                    assert!(!is_model_downloaded(&ctx, other), "cross-model leakage to {other} from {model_name}");
                }
            }
            for (idx, f) in files.iter().enumerate() {
                assert_eq!(
                    find_repo_file(&models_dir, repo_id, f).is_some(),
                    written[idx],
                    "find_repo_file model={model_name} file={f} mode={mode} omit={omit_pos}"
                );
            }
            let _ = std::fs::remove_dir_all(&root);
        }

        #[test]
        fn prop_find_repo_file_prefers_refs_main(
            commit_a_raw in prop_text(vec!['a', 'b', '1', '2'], 6),
            commit_b_raw in prop_text(vec!['c', 'd', '3', '4'], 6),
            mode in 0..3usize,
            filename_tok in prop_token(vec!["model.onnx", "missing.bin"]),
        ) {
            let root = prop_temp_dir("findrepo");
            let models_dir = root.join("models");
            let repo_id = "SmilingWolf/wd-eva02-large-tagger-v3";
            let repo_dir = hf_repo_dir(&models_dir, repo_id);
            let commit_a = format!("a{commit_a_raw}x");
            let mut commit_b = format!("b{commit_b_raw}x");
            if commit_b == commit_a {
                commit_b.push('z');
            }
            for (commit, content) in [(&commit_a, "weights-a".as_bytes()), (&commit_b, "weights-b".as_bytes())] {
                let snap = repo_dir.join("snapshots").join(commit);
                std::fs::create_dir_all(&snap).unwrap();
                let data: &[u8] = if mode == 2 && commit == &commit_b { b"" } else { content };
                std::fs::write(snap.join("model.onnx"), data).unwrap();
            }
            if mode != 1 {
                let refs = repo_dir.join("refs");
                std::fs::create_dir_all(&refs).unwrap();
                std::fs::write(refs.join("main"), format!("{commit_b}\n")).unwrap();
            }
            let got = find_repo_file(&models_dir, repo_id, filename_tok);
            if filename_tok != "model.onnx" {
                assert!(got.is_none(), "missing file must not be found: {got:?}");
            } else {
                let exp_commit = match mode {
                    0 => commit_b.clone(),
                    2 => commit_a.clone(),
                    _ => {
                        if commit_a < commit_b { commit_a.clone() } else { commit_b.clone() }
                    }
                };
                let expected = repo_dir.join("snapshots").join(&exp_commit).join(filename_tok);
                assert_eq!(got, Some(expected), "mode={mode} a={commit_a} b={commit_b}");
            }
            let _ = std::fs::remove_dir_all(&root);
        }
    }

    proptest! {
        #![proptest_config(ProptestConfig::with_cases(48))]

        #[test]
        fn prop_slugify_jobid_and_random_hex(
            text in prop_text(vec!['A', 'z', '0', ' ', '-', '_', '.', '!', 'é', '\t'], 48),
            hex_chars in prop::collection::vec(
                prop_token(vec!["0", "9", "a", "f"]),
                64usize,
            ),
            hex_len in 0..70usize,
            mutate_kind in 0..4usize,
            mutate_pos in 0..64usize,
            rand_bytes in 0..=64usize,
        ) {
            let slug = slugify(&text);
            assert!(!slug.is_empty(), "text={text:?}");
            assert!(slug.chars().count() <= 64, "slug={slug:?}");
            assert!(slug.chars().all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '-' || c == '.'), "slug={slug:?} text={text:?}");
            assert!(!slug.starts_with(['-', '.', '_']), "slug={slug:?}");
            assert!(!slug.ends_with(['-', '.', '_']), "slug={slug:?}");
            assert!(!slug.contains("--"), "slug={slug:?}");
            assert_eq!(slugify(&slug), slug, "slugify not idempotent for {slug:?}");
            assert_eq!(slugify(&text), slug, "slugify not deterministic");

            let mut id: String = hex_chars.iter().take(hex_len).copied().collect();
            if mutate_kind > 0 && mutate_pos < id.len() {
                let replacement = ["A", "G", "-", "é"][mutate_kind - 1];
                id.replace_range(mutate_pos..mutate_pos + 1, replacement);
            }
            let expected_valid = id.len() >= 12
                && id.len() <= 64
                && id.chars().all(|c| c.is_ascii_hexdigit() && !c.is_ascii_uppercase());
            assert_eq!(valid_job_id(&id), expected_valid, "id={id:?}");

            let hex = random_hex(rand_bytes);
            assert_eq!(hex.len(), rand_bytes * 2);
            assert!(hex.chars().all(|c| c.is_ascii_hexdigit() && !c.is_ascii_uppercase()), "hex={hex:?}");
        }

        #[test]
        fn prop_ort_threads_idle_and_env_parsing(
            parallelism in 0..256usize,
            env_kind in 0..5usize,
            env_num in -1000i64..100000,
            env_text in prop_text(vec!['0', '1', '9', ' ', '+', '-', 'x', '.', 'é'], 12),
            cuda_primary in any::<bool>(),
        ) {
            let env_val: Option<String> = match env_kind {
                0 => None,
                1 => Some(env_num.to_string()),
                2 => Some(format!("  {env_num} ")),
                3 => Some(env_text.clone()),
                _ => Some("99999999999999999999999999".into()),
            };
            let got_threads = ort_intra_threads(parallelism, env_val.as_deref());
            let expected_threads = match env_val.as_deref() {
                Some(v) => match v.trim().parse::<usize>() {
                    Ok(n) if n >= 1 => n.min(64),
                    _ => parallelism.clamp(1, 8),
                },
                None => parallelism.clamp(1, 8),
            };
            assert_eq!(got_threads, expected_threads, "par={parallelism} env={env_val:?}");
            assert!((1..=64).contains(&got_threads));

            let got_idle = idle_timeout_secs(env_val.as_deref());
            let expected_idle = match env_val.as_deref() {
                Some(v) => v.trim().parse::<i64>().map(|n| n.clamp(0, 86400) as u64).unwrap_or(60),
                None => 60,
            };
            assert_eq!(got_idle, expected_idle, "env={env_val:?}");
            assert!(got_idle <= 86400);

            // Env-backed parsers must agree with the current process env.
            let env_device = std::env::var("BLOMBOORU_WD_TAGGER_DEVICE").unwrap_or_default();
            let exp_pref = match env_device.trim().to_lowercase().as_str() {
                "cuda" => DevicePref::Cuda,
                "cpu" => DevicePref::Cpu,
                _ => DevicePref::Auto,
            };
            assert_eq!(device_pref(), exp_pref);
            let env_arena = std::env::var("BLOMBOORU_WD_TAGGER_CPU_ARENA").unwrap_or_default();
            let exp_arena = match env_arena.trim().to_lowercase().as_str() {
                "1" | "true" | "yes" | "on" => true,
                "0" | "false" | "no" | "off" => false,
                _ => !cuda_primary,
            };
            assert_eq!(cpu_arena_enabled(cuda_primary), exp_arena);
            assert!((1..=64).contains(&ort_threads()));
            assert!(idle_timeout() <= 86400);
        }

        #[test]
        fn prop_sanitize_classify_and_safe_model_dir(
            raw in prop_text(vec!['a', 'A', '1', '/', '\\', '.', '_', '-', ' ', 'é', '\0', '\t'], 40),
            stem_text in prop_text(vec!['m', 'o', 'd', 'e', 'l', '1', '_', '-'], 12),
            ext_tok in prop_token(vec![
                ".onnx", ".ONNX", ".csv", ".Csv", ".json", ".txt", ".data",
                ".onnx.data", ".bin", ".pb", ".weights", ".exe", "",
            ]),
            special_tok in prop_token(vec!["", "config.json", "CONFIG.JSON", "model_config.json", "preprocessor_config.json", "tags.json"]),
            slug_text in prop_text(vec!['a', '/', '\\', '.', 'b', '_', '-', ' '], 20),
        ) {
            // sanitize_uploaded_filename oracle (same documented rules).
            let expected_sanitize: Option<String> = if raw.is_empty() || raw.contains('\0') {
                None
            } else {
                let cleaned = raw.trim().replace('\\', "/");
                let base = Path::new(&cleaned)
                    .file_name()
                    .map(|s| s.to_string_lossy().into_owned())
                    .unwrap_or_default();
                if base.is_empty()
                    || base == "."
                    || base == ".."
                    || base.starts_with('.')
                    || base.len() > 200
                    || base.chars().any(|c| (c as u32) < 0x20 || (c as u32) == 0x7f)
                {
                    None
                } else {
                    Some(base)
                }
            };
            match (sanitize_uploaded_filename(&raw), &expected_sanitize) {
                (Ok(got), Some(exp)) => {
                    assert_eq!(&got, exp, "raw={raw:?}");
                    assert!(!got.contains(['/', '\\']));
                    assert!(!got.starts_with('.'));
                    assert!(got.chars().all(|c| (c as u32) >= 0x20 && (c as u32) != 0x7f));
                }
                (Err(_), None) => {}
                (got, exp) => panic!("sanitize mismatch raw={raw:?}: got={got:?} exp={exp:?}"),
            }

            // classify_uploaded_filename on a safe constructed name.
            let filename = if !special_tok.is_empty() {
                special_tok.to_string()
            } else {
                format!("f{stem_text}{ext_tok}")
            };
            let lower = filename.to_lowercase();
            let exp_role: Option<&str> = if ["config.json", "preprocessor_config.json", "model_config.json"].contains(&lower.as_str()) {
                Some("config")
            } else {
                let ext = Path::new(&lower)
                    .extension()
                    .map(|e| {
                        let s = format!(".{}", e.to_string_lossy());
                        // Leak-free owned check via match on the string.
                        s
                    })
                    .unwrap_or_default();
                match ext.as_str() {
                    ".onnx" => Some("model"),
                    ".csv" | ".json" | ".txt" => Some("label"),
                    ".data" | ".pb" | ".bin" | ".weights" => Some("extra"),
                    _ => None,
                }
            };
            match (classify_uploaded_filename(&filename), exp_role) {
                (Ok((safe, role)), Some(exp)) => {
                    assert_eq!(safe, filename);
                    assert_eq!(role, exp, "filename={filename:?}");
                }
                (Err(_), None) => {}
                (got, exp) => panic!("classify mismatch filename={filename:?}: got={got:?} exp_role={exp:?}"),
            }

            // safe_model_dir rejects traversal-shaped slugs, accepts plain ones.
            let root = prop_temp_dir("safedir");
            let ctx = TaggerCtx {
                models_dir: root.clone(),
                custom_models_dir: root.clone(),
                data_dir: root.clone(),
            };
            // On Windows an all-spaces slug canonicalizes to the root itself
            // (trailing-space trimming), so it is rejected as escaping too.
            let expected_err = slug_text.is_empty()
                || slug_text.contains('/')
                || slug_text.contains('\\')
                || slug_text.contains("..")
                || slug_text.starts_with('.')
                || (cfg!(windows)
                    && !slug_text.is_empty()
                    && slug_text
                        .chars()
                        .all(|c| c == '.' || c.is_whitespace()));
            match safe_model_dir(&ctx, &slug_text) {
                Err(_) => assert!(expected_err, "slug={slug_text:?} unexpectedly rejected"),
                Ok(p) => {
                    assert!(!expected_err, "slug={slug_text:?} unexpectedly accepted -> {p:?}");
                    assert_eq!(p, root.join(&slug_text));
                }
            }
            let _ = std::fs::remove_dir_all(&root);
        }

        #[test]
        fn prop_parse_model_config_json_shapes(
            size_mode in 0..7usize,
            size_val in 64i64..1500,
            interp_tok in prop_token(vec!["bicubic", "cubic", "bilinear", "linear", "lanczos", "bogus"]),
            use_resample in any::<bool>(),
            resample_val in -1i64..5,
            crop_tok in prop_token(vec!["squash", "border", "pad", "letterbox", "center", ""]),
            fill_mode in 0..5usize,
            mean_mode in 0..5usize,
            do_rescale_false in any::<bool>(),
            num_classes_val in -5i64..5000,
            hf_text in prop_text(vec!['o', 'w', 'n', 'e', 'r', '/', 'm', ' ', '-'], 16),
            arch_text in prop_text(vec!['V', 'i', 't', ' ', 'x'], 10),
        ) {
            let dir = prop_temp_dir("modelcfg");
            let path = dir.join("config.json");
            let mut obj = Map::new();
            match size_mode {
                0 => { obj.insert("input_size".into(), json!(size_val)); }
                1 => { obj.insert("input_size".into(), json!([3, size_val, size_val])); }
                2 => { obj.insert("input_size".into(), json!([size_val, size_val, 3])); }
                3 => { obj.insert("test_input_size".into(), json!([1, 3, size_val, size_val])); }
                4 => { obj.insert("input_size".into(), json!([size_val, size_val])); }
                5 => { obj.insert("input_size".into(), json!("448")); }
                _ => { obj.insert("size".into(), json!({"height": size_val})); }
            }
            if use_resample {
                obj.insert("resample".into(), json!(resample_val));
            } else {
                obj.insert("interpolation".into(), json!(interp_tok));
            }
            obj.insert("crop_mode".into(), json!(crop_tok));
            match fill_mode {
                1 => { obj.insert("fill_color".into(), json!(0)); }
                2 => { obj.insert("fill_color".into(), json!(255)); }
                3 => { obj.insert("fill_color".into(), json!([0, 0, 0])); }
                4 => { obj.insert("fill_color".into(), json!([1, 0, 0])); }
                _ => {}
            }
            let (mean_arr, std_arr): (Option<Value>, Option<Value>) = match mean_mode {
                0 => (Some(json!([0.485, 0.456, 0.406])), Some(json!([0.229, 0.224, 0.225]))),
                1 => (Some(json!([0.5, 0.5, 0.5])), Some(json!([0.5, 0.5, 0.5]))),
                2 => (Some(json!([0.0, 0.0, 0.0])), Some(json!([1.0, 1.0, 1.0]))),
                3 => (Some(json!([0.1, 0.2, 0.3])), Some(json!([2.0, 2.0, 2.0]))),
                _ => (Some(json!([0.1, 0.2, 0.3])), None),
            };
            if let Some(m) = &mean_arr {
                obj.insert("mean".into(), m.clone());
            }
            if let Some(s) = &std_arr {
                obj.insert("std".into(), s.clone());
            }
            if do_rescale_false {
                obj.insert("do_rescale".into(), json!(false));
            }
            obj.insert("num_classes".into(), json!(num_classes_val));
            obj.insert("hf_hub_id".into(), json!(hf_text.clone()));
            obj.insert("architecture".into(), json!(arch_text.clone()));
            std::fs::write(&path, Value::Object(obj.clone()).to_string()).unwrap();

            let (overrides, suggested, num_classes, hf, arch) =
                parse_model_config_json(&path).unwrap_or_else(|e| panic!("model config parse failed: {e} obj={obj:?}"));
            // input size / layout
            match size_mode {
                0 | 6 => assert_eq!(overrides.get("input_size"), Some(&json!(size_val)), "mode={size_mode}"),
                1 | 3 => {
                    assert_eq!(overrides.get("input_layout"), Some(&json!("nchw")));
                    assert_eq!(overrides.get("input_size"), Some(&json!(size_val)));
                }
                2 => {
                    assert_eq!(overrides.get("input_layout"), Some(&json!("nhwc")));
                    assert_eq!(overrides.get("input_size"), Some(&json!(size_val)));
                }
                _ => assert!(!overrides.contains_key("input_size"), "mode={size_mode} overrides={overrides:?}"),
            }
            // interpolation
            if use_resample {
                let exp_interp = match resample_val {
                    1 => Some("lanczos"),
                    2 => Some("bilinear"),
                    3 => Some("bicubic"),
                    _ => None,
                };
                match exp_interp {
                    Some(e) => assert_eq!(overrides.get("interpolation"), Some(&json!(e))),
                    None => assert!(!overrides.contains_key("interpolation")),
                }
            } else {
                let exp_interp = match interp_tok {
                    "bicubic" | "cubic" => Some("bicubic"),
                    "bilinear" | "linear" => Some("bilinear"),
                    "lanczos" => Some("lanczos"),
                    _ => None,
                };
                match exp_interp {
                    Some(e) => assert_eq!(overrides.get("interpolation"), Some(&json!(e))),
                    None => assert!(!overrides.contains_key("interpolation"), "tok={interp_tok}"),
                }
            }
            // resize mode from crop_mode / fill
            let black_fill = fill_mode == 1 || fill_mode == 3;
            let exp_resize: Option<&str> = match crop_tok {
                "squash" => Some("stretch"),
                "border" | "pad" | "letterbox" => Some(if black_fill { "pad_black" } else { "pad_white" }),
                _ => None,
            };
            match exp_resize {
                Some(e) => assert_eq!(overrides.get("resize_mode"), Some(&json!(e)), "crop={crop_tok} fill={fill_mode}"),
                None => assert!(!overrides.contains_key("resize_mode")),
            }
            // normalization from mean/std pair
            if mean_mode <= 3 {
                let exp_norm = ["imagenet", "minus_one_to_one", "zero_to_one", "custom"][mean_mode];
                assert_eq!(overrides.get("normalization"), Some(&json!(exp_norm)), "mean_mode={mean_mode}");
                assert_eq!(overrides.get("color_space"), Some(&json!("rgb")));
            } else if do_rescale_false {
                assert_eq!(overrides.get("normalization"), Some(&json!("none_255")));
            }
            assert_eq!(num_classes, if num_classes_val > 0 { Some(num_classes_val) } else { None });
            let hf_trim = hf_text.trim();
            let exp_hf: Option<String> = if hf_trim.is_empty() { None } else { Some(hf_trim.to_string()) };
            assert_eq!(hf, exp_hf);
            assert_eq!(arch, Some(arch_text.clone()));
            let exp_suggested: Option<String> = if !hf_trim.is_empty() {
                Some(hf_trim.rsplit('/').next().unwrap_or(hf_trim).to_string())
            } else if !arch_text.trim().is_empty() {
                Some(arch_text.trim().to_string())
            } else {
                None
            };
            assert_eq!(suggested, exp_suggested, "hf={hf_text:?} arch={arch_text:?}");
            // is_model_config_json classification for this object.
            let has_label_key = ["categories", "tag_map", "idx_to_tag", "tag_mapping"].iter().any(|k| obj.contains_key(*k));
            let has_config_key = ["input_size", "test_input_size", "pretrained_cfg", "mean", "std", "image_mean", "image_std", "interpolation", "crop_mode", "architecture", "hf_hub_id"].iter().any(|k| obj.contains_key(*k));
            assert_eq!(is_model_config_json(&path), has_config_key && !has_label_key);
            let _ = std::fs::remove_dir_all(&dir);
        }

        #[test]
        fn prop_create_job_files_promotion_accounting(
            base_id in 0..100000i32,
            n_ids in 1..=6usize,
            dup_first in any::<bool>(),
            completed_mask in prop::collection::vec(any::<bool>(), 6usize),
            error_mask in prop::collection::vec(any::<bool>(), 6usize),
            has_new in any::<bool>(),
        ) {
            let root = prop_temp_dir("jobfiles");
            let jobs_dir = root.join("jobs");
            let ids: Vec<i32> = (0..n_ids).map(|i| base_id + i as i32).collect();
            let mut media_ids = ids.clone();
            if dup_first && !media_ids.is_empty() {
                let first = media_ids[0];
                media_ids.push(first);
            }
            let mut initial: Vec<Value> = Vec::new();
            let mut completed_count = 0usize;
            for (i, mid) in ids.iter().enumerate() {
                if completed_mask[i] {
                    completed_count += 1;
                    if error_mask[i] {
                        initial.push(json!({"media_id": mid, "status": "error", "error": "boom"}));
                    } else {
                        initial.push(json!({"media_id": mid, "status": "ok", "tags": ["a b", "c"], "has_new_tags": has_new}));
                    }
                }
            }
            let mut local: HashMap<i32, LocalFrameCheckpointData> = HashMap::new();
            let mut external: HashMap<i32, ExternalFrameCheckpointData> = HashMap::new();
            for mid in &ids {
                local.insert(*mid, (vec![0.5, 1.5], vec![vec![0.9f32, 0.1]]));
                external.insert(*mid, (vec![0.5, 1.5], vec![vec![PredictedTag::new("a", "general", 0.8)]]));
            }
            let meta = create_job_files(
                &jobs_dir,
                &media_ids,
                json!({"model_name": "wd-eva02-large-tagger-v3"}),
                Some(&initial),
                Some(&local),
                Some(&external),
            )
            .unwrap_or_else(|e| panic!("create_job_files failed: {e}"));
            let job_id = meta.get("id").and_then(Value::as_str).unwrap().to_string();
            assert!(valid_job_id(&job_id));
            assert_eq!(meta["total"], json!(ids.len()));
            assert_eq!(meta["processed"], json!(completed_count));
            let exp_status = if completed_count >= ids.len() { "completed" } else { "queued" };
            assert_eq!(meta["status"], json!(exp_status));
            let on_disk: Value = serde_json::from_str(
                &std::fs::read_to_string(jobs_dir.join(&job_id).join("media_ids.json")).unwrap(),
            )
            .unwrap();
            assert_eq!(on_disk, json!(ids));
            let ckpt_dir = job_checkpoints_dir(&jobs_dir, &job_id);
            for (i, mid) in ids.iter().enumerate() {
                let expect_ckpt = !completed_mask[i];
                assert_eq!(load_local_frame_checkpoint(&ckpt_dir, *mid).is_some(), expect_ckpt, "local mid={mid}");
                assert_eq!(load_external_frame_checkpoint(&ckpt_dir, *mid).is_some(), expect_ckpt, "external mid={mid}");
            }
            let _ = std::fs::remove_dir_all(&root);
        }

        #[test]
        fn prop_settings_snapshot_hides_secret_and_applies_fallbacks(
            ext_enabled in any::<bool>(),
            provider_tok in prop_token(vec!["blombooru_tagger", "danbooru_autotagger", "generic"]),
            model_text in prop_text(vec!['m', ' ', 'x'], 10),
            ext_model_text in prop_text(vec!['e', ' ', 'y'], 10),
            secret_num in 0..1_000_000i64,
            gen_thr in prop_score_f64(),
            char_thr in prop_score_f64(),
            hide_rating in any::<bool>(),
            chars_first in any::<bool>(),
            dedup_raw in -50i64..100,
            mf_max_raw in -10i64..80,
            mf_cons_raw in -20i64..200,
            mf_enabled_kind in 0..3usize,
            timeout_val in 0..1000i64,
        ) {
            let secret = format!("SECRET-{secret_num}-XYZ");
            let mut wd_map = Map::new();
            wd_map.insert("model_name".into(), json!("local-model"));
            wd_map.insert("multi_frame_max_frames".into(), json!(mf_max_raw));
            wd_map.insert("multi_frame_consistency".into(), json!(mf_cons_raw));
            if mf_enabled_kind == 1 {
                wd_map.insert("multi_frame_enabled".into(), json!(false));
            } else if mf_enabled_kind == 2 {
                wd_map.insert("multi_frame_enabled".into(), json!(true));
            }
            wd_map.insert("external".into(), json!({
                "enabled": ext_enabled,
                "provider": provider_tok,
                "url": "https://tagger.example.com",
                "api_key": secret.clone(),
                "model_name": ext_model_text.trim(),
                "timeout_seconds": timeout_val,
            }));
            let wd = Value::Object(wd_map);
            let snap = build_settings_snapshot(&wd, &model_text, gen_thr, char_thr, hide_rating, chars_first, dedup_raw);
            assert!(!snap.to_string().contains(&secret), "secret leaked into snapshot: {snap}");
            prop_close(snap["general_threshold"].as_f64().unwrap(), gen_thr);
            prop_close(snap["character_threshold"].as_f64().unwrap(), char_thr);
            assert_eq!(snap["hide_rating_tags"], json!(hide_rating));
            assert_eq!(snap["character_tags_first"], json!(chars_first));
            let mf = &snap["multi_frame"];
            assert_eq!(mf["max_frames"], json!(mf_max_raw.clamp(1, 32)));
            assert_eq!(mf["consistency_percent"], json!(mf_cons_raw.clamp(1, 100)));
            assert_eq!(mf["dedup_max_distance"], json!(dedup_raw.max(0)));
            assert_eq!(mf["enabled"], json!(mf_enabled_kind != 1));
            if !ext_enabled {
                assert_eq!(snap["external_enabled"], json!(false));
                assert_eq!(snap["model_name"], json!(model_text));
            } else {
                assert_eq!(snap["external_enabled"], json!(true));
                assert_eq!(snap["external_provider"], json!(provider_tok));
                let exp_model: String = if provider_tok == PROVIDER_BLOMBOORU_TAGGER {
                    let m = model_text.trim();
                    let chosen = if m.is_empty() { ext_model_text.trim() } else { m };
                    if chosen.is_empty() { provider_tok.to_string() } else { chosen.to_string() }
                } else {
                    provider_tok.to_string()
                };
                assert_eq!(snap["model_name"], json!(exp_model), "provider={provider_tok} model={model_text:?} ext={ext_model_text:?}");
                assert_eq!(snap["external_timeout_seconds"], json!(timeout_val));
            }
        }

        #[test]
        fn prop_encode_png_flatten_alpha_and_video_paths(
            w in 1..=40u32,
            h in 1..=40u32,
            r in 0..=255u8,
            g in 0..=255u8,
            b in 0..=255u8,
            a in 0..=255u8,
            max_side in prop::sample::select(vec![0usize, 1, 64, 768, 800, 2000]),
            ext_tok in prop_token(vec!["mp4", "MP4", "mov", "mkv", "webm", "avi", "txt", "mp44", ""]),
        ) {
            let img = image::DynamicImage::ImageRgb8(image::RgbImage::from_pixel(w, h, image::Rgb([r, g, b])));
            let bytes = encode_frame_png(&img, max_side);
            assert!(!bytes.is_empty());
            let decoded = image::load_from_memory(&bytes).expect("encoded png must decode");
            let limit = (max_side.max(768)) as u32;
            assert!(decoded.width() <= limit && decoded.height() <= limit, "decoded {}x{} limit={limit}", decoded.width(), decoded.height());
            if w.max(h) <= limit {
                assert_eq!((decoded.width(), decoded.height()), (w, h));
            }

            let rgba = image::DynamicImage::ImageRgba8(image::RgbaImage::from_pixel(2, 2, image::Rgba([r, g, b, a])));
            let flat = flatten_to_rgb(&rgba).to_rgb8();
            let alpha = a as f32 / 255.0;
            let expected_px = [
                (r as f32 * alpha + 255.0 * (1.0 - alpha)).round() as u8,
                (g as f32 * alpha + 255.0 * (1.0 - alpha)).round() as u8,
                (b as f32 * alpha + 255.0 * (1.0 - alpha)).round() as u8,
            ];
            for px in flat.pixels() {
                assert_eq!(px.0, expected_px, "rgba=({r},{g},{b},{a})");
            }

            let filename = if ext_tok.is_empty() { "clip".to_string() } else { format!("clip.{ext_tok}") };
            let expected_video = ["mp4", "mov", "mkv", "webm", "avi", "m4v", "ts", "mts", "m2ts", "flv", "wmv", "mpg", "mpeg", "3gp"]
                .contains(&ext_tok.to_lowercase().as_str());
            assert_eq!(is_video_path(Path::new(&filename)), expected_video, "filename={filename}");
        }

        #[test]
        fn prop_extract_tag_names_and_external_config_lookup(
            entries_in in prop::collection::vec(
                (
                    0..4usize, // string | object-name | object-no-name | other
                    prop_text(vec!['a', ' ', 'b', '_'], 8),
                ),
                0..=6usize,
            ),
            model_tok in prop_token(vec!["m1", "model-a", ""]),
            cfg_present in any::<bool>(),
        ) {
            let mut arr: Vec<Value> = Vec::new();
            let mut expected: Vec<String> = Vec::new();
            for (i, (kind, text)) in entries_in.iter().enumerate() {
                let _ = i;
                match kind {
                    0 => {
                        arr.push(json!(text));
                        if !text.is_empty() {
                            expected.push(text.replace(' ', "_"));
                        }
                    }
                    1 => {
                        arr.push(json!({"name": text}));
                        if !text.is_empty() {
                            expected.push(text.replace(' ', "_"));
                        }
                    }
                    2 => arr.push(json!({"other": text})),
                    _ => arr.push(json!(42)),
                }
            }
            assert_eq!(extract_tag_names(Some(&Value::Array(arr))), expected);
            assert!(extract_tag_names(None).is_empty());
            assert!(extract_tag_names(Some(&json!({"name": "x"}))).is_empty());

            let ext = if cfg_present {
                let mut ms = Map::new();
                ms.insert(model_tok.to_string(), json!({"batch_size": 3}));
                json!({"model_settings": ms})
            } else {
                json!({})
            };
            let got = resolve_external_inference_config(&ext, model_tok);
            if cfg_present {
                assert_eq!(got, Some(json!({"batch_size": 3})));
            } else {
                assert_eq!(got, None);
            }
            assert_eq!(resolve_external_inference_config(&ext, "nope"), None);
        }
    }
}
