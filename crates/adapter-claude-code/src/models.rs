//! Claude Code's versioned model catalog and the merge with the runtime's live answer (the
//! model half of `adapter.ts`). The runtime's `initialize` answer is the short interactive
//! picker list, including a synthetic `default` row, so live discovery is merged with this
//! catalog instead of replacing it.
use std::{
    collections::HashMap,
    sync::{LazyLock, Mutex},
};

use egoista_contracts as c;
use regex::Regex;
use serde_json::{Value, json};

pub const FULL_EFFORTS: &[&str] = &["low", "medium", "high", "xhigh", "max"];
/// Ultracode is the top level of Claude's effort control, but not an API effort: the CLI reads
/// it as the `ultracode` flag setting plus xhigh effort.
pub const CLAUDE_ULTRACODE_EFFORT: &str = "ultracode";
pub const CLAUDE_EFFORTS: &[&str] = &["low", "medium", "high", "xhigh", "max", CLAUDE_ULTRACODE_EFFORT];

#[derive(Debug, Clone, PartialEq)]
struct Row {
    id: String,
    display_name: String,
    description: String,
    is_default: bool,
    efforts: Vec<String>,
    default_effort: Option<String>,
}

impl Row {
    fn to_model(&self) -> c::Model {
        let mut v = json!({
            "id": self.id, "displayName": self.display_name, "description": self.description,
            "isDefault": self.is_default, "reasoningEfforts": self.efforts, "serviceTiers": [],
        });
        if let Some(e) = &self.default_effort {
            v["defaultReasoningEffort"] = e.clone().into();
        }
        serde_json::from_value(v).expect("model shape")
    }
}

fn catalog_row(id: &str, name: &str, description: &str, efforts: &[&str], is_default: bool, default_effort: &str) -> Row {
    Row {
        id: id.into(),
        display_name: name.into(),
        description: description.into(),
        is_default,
        efforts: efforts.iter().map(|s| s.to_string()).collect(),
        default_effort: (!efforts.is_empty()).then(|| default_effort.to_owned()),
    }
}

/// The current lineup first in tier order (Fable, Opus, Sonnet, Haiku); older generations
/// follow, newest first and in tier order within one generation.
static CATALOG: LazyLock<Vec<Row>> = LazyLock::new(|| {
    let f = FULL_EFFORTS;
    vec![
        catalog_row("claude-fable-5-1", "Fable 5.1", "Long-horizon reasoning and coding", f, false, "high"),
        catalog_row("claude-opus-5-5", "Opus 5.5", "Deep reasoning", f, true, "high"),
        catalog_row("claude-sonnet-5-5", "Sonnet 5.5", "Balanced speed and capability", f, false, "high"),
        catalog_row("claude-haiku-5-5", "Haiku 5.5", "Fastest and cheapest", f, false, "high"),
        catalog_row("claude-fable-5", "Fable 5", "Previous Fable generation", f, false, "high"),
        catalog_row("claude-opus-5", "Opus 5", "Previous Opus generation", f, false, "high"),
        catalog_row("claude-sonnet-5", "Sonnet 5", "Previous Sonnet generation", f, false, "high"),
        catalog_row("claude-opus-4-8", "Opus 4.8", "Older Opus generation", f, false, "high"),
        catalog_row("claude-opus-4-7", "Opus 4.7", "Older Opus generation", f, false, "xhigh"),
        catalog_row("claude-opus-4-6", "Opus 4.6", "Older Opus generation", &["low", "medium", "high", "max"], false, "high"),
        catalog_row("claude-sonnet-4-6", "Sonnet 4.6", "Older Sonnet generation", &["low", "medium", "high", "max"], false, "high"),
        catalog_row("claude-opus-4-5", "Opus 4.5", "Older Opus generation", &["low", "medium", "high"], false, "high"),
        catalog_row("claude-haiku-4-5", "Haiku 4.5", "Previous Haiku generation", &[], false, "high"),
    ]
});

pub fn claude_models() -> Vec<c::Model> {
    CATALOG.iter().map(Row::to_model).collect()
}

/// The last live answer per Claude config directory, for this process. Live rows use the
/// runtime's alias ids (`opus`, `claude-fable-5-1[1m]`) where the catalog uses versioned ids, so
/// answering a slow discovery with the catalog would change the ids behind the user's choices.
static LAST_DISCOVERED: LazyLock<Mutex<HashMap<String, Vec<c::Model>>>> = LazyLock::new(Default::default);

pub fn last_discovered(key: &str) -> Option<Vec<c::Model>> {
    LAST_DISCOVERED.lock().unwrap().get(key).cloned()
}

pub fn remember_discovered(key: &str, models: Vec<c::Model>) {
    LAST_DISCOVERED.lock().unwrap().insert(key.to_owned(), models);
}

/// `effort` and `settings` the query options carry for a requested effort level.
pub fn claude_effort_options(effort: Option<&str>) -> Result<(Option<String>, Option<Value>), String> {
    let Some(effort) = effort else { return Ok((None, None)) };
    if !CLAUDE_EFFORTS.contains(&effort) {
        return Err(format!("Invalid effort: {effort}"));
    }
    Ok(if effort == CLAUDE_ULTRACODE_EFFORT {
        (Some("xhigh".into()), Some(json!({ "ultracode": true })))
    } else {
        (Some(effort.into()), None)
    })
}

/// Ultracode is offered only while dynamic workflows are enabled and the model supports xhigh.
pub fn with_ultracode(mut model: c::Model, available: bool) -> c::Model {
    let has = |e: &str| model.reasoning_efforts.iter().any(|x| x == e);
    if !available || !has("xhigh") || has(CLAUDE_ULTRACODE_EFFORT) {
        return model;
    }
    model.reasoning_efforts.push(CLAUDE_ULTRACODE_EFFORT.into());
    model
}

struct Discovered {
    row: Row,
    resolved_id: String,
}

fn resolved_sdk_model_id(model: &Value) -> String {
    let value = model.get("value").and_then(Value::as_str).unwrap_or_default();
    let resolved = model.get("resolvedModel").and_then(Value::as_str).map(str::trim).filter(|s| !s.is_empty()).unwrap_or(value);
    if value.ends_with("[1m]") && !resolved.ends_with("[1m]") { format!("{resolved}[1m]") } else { resolved.to_owned() }
}

fn claude_model_family(id: &str) -> String {
    static DATE: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"-\d{8}$").unwrap());
    let id = id.strip_suffix("[1m]").unwrap_or(id);
    DATE.replace(id, "").into_owned()
}

static VERSIONED_ID: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"^claude-(fable|opus|sonnet|haiku)-(\d+)(?:-(\d+))?$").unwrap());
const TIERS: [&str; 4] = ["fable", "opus", "sonnet", "haiku"];

#[derive(Clone, Copy)]
struct Release {
    tier: usize,
    major: u64,
    minor: u64,
}

fn claude_release(id: &str) -> Option<Release> {
    let family = claude_model_family(id);
    let m = VERSIONED_ID.captures(&family)?;
    Some(Release {
        tier: TIERS.iter().position(|t| *t == &m[1])?,
        major: m[2].parse().ok()?,
        minor: m.get(3).and_then(|x| x.as_str().parse().ok()).unwrap_or(0),
    })
}

/// Newest generation first (descending).
fn compare_generations(l: Release, r: Release) -> std::cmp::Ordering {
    r.major.cmp(&l.major).then(r.minor.cmp(&l.minor))
}

fn versioned_name(id: &str) -> Option<String> {
    let family = claude_model_family(id);
    let m = VERSIONED_ID.captures(&family)?;
    let tier = &m[1];
    let mut name = tier[..1].to_uppercase();
    name.push_str(&tier[1..]);
    Some(match m.get(3) {
        Some(minor) => format!("{name} {}.{}", &m[2], minor.as_str()),
        None => format!("{name} {}", &m[2]),
    })
}

fn map_sdk_model(model: &Value, id: Option<&str>) -> Discovered {
    let value = model.get("value").and_then(Value::as_str).unwrap_or_default();
    let efforts: Vec<String> = match model.get("supportedEffortLevels").and_then(Value::as_array) {
        Some(levels) => levels.iter().filter_map(|l| l.as_str().map(String::from)).collect(),
        None if model.get("supportsEffort").and_then(Value::as_bool) == Some(true) => FULL_EFFORTS.iter().map(|s| s.to_string()).collect(),
        None => vec![],
    };
    let resolved_id = resolved_sdk_model_id(model);
    let text = |k: &str| model.get(k).and_then(Value::as_str).unwrap_or_default().to_owned();
    Discovered {
        row: Row {
            id: id.unwrap_or(value).to_owned(),
            display_name: versioned_name(&resolved_id).unwrap_or_else(|| text("displayName")),
            description: text("description"),
            is_default: false,
            default_effort: (!efforts.is_empty()).then(|| "high".to_owned()),
            efforts,
        },
        resolved_id,
    }
}

/// The newest generation of each tier comes first, in tier order; older generations follow,
/// newest first and in tier order within one generation. Ids without a recognizable version
/// keep their order after the versioned ones.
fn order_models(rows: Vec<Discovered>) -> Vec<Row> {
    let releases: Vec<Option<Release>> = rows.iter().map(|r| claude_release(&r.resolved_id)).collect();
    let mut newest: HashMap<usize, Release> = HashMap::new();
    for r in releases.iter().flatten() {
        let e = newest.entry(r.tier).or_insert(*r);
        if compare_generations(*r, *e).is_lt() {
            *e = *r;
        }
    }
    let group = |r: &Option<Release>| match r {
        None => 2,
        Some(r) => u8::from(!compare_generations(*r, newest[&r.tier]).is_eq()),
    };
    let mut indexed: Vec<(Discovered, Option<Release>)> = rows.into_iter().zip(releases).collect();
    // Vec::sort_by is stable, as Array.sort is.
    indexed.sort_by(|(_, l), (_, r)| {
        let (lg, rg) = (group(l), group(r));
        if lg != rg {
            return lg.cmp(&rg);
        }
        let (Some(l), Some(r)) = (l, r) else { return std::cmp::Ordering::Equal };
        if lg == 0 {
            return l.tier.cmp(&r.tier);
        }
        compare_generations(*l, *r).then(l.tier.cmp(&r.tier))
    });
    indexed.into_iter().map(|(d, _)| d.row).collect()
}

/// Merges the runtime's `models` (SDK `ModelInfo` rows) into the catalog.
pub fn merge_claude_models(models: &[Value]) -> Vec<c::Model> {
    let value_of = |m: &Value| m.get("value").and_then(Value::as_str).unwrap_or_default().to_owned();
    let default_entry = models.iter().find(|m| value_of(m) == "default");
    let default_resolved = default_entry.map(resolved_sdk_model_id);
    let mut discovered: Vec<Discovered> = vec![];
    for m in models.iter().filter(|m| value_of(m) != "default") {
        let d = map_sdk_model(m, None);
        if !discovered.iter().any(|x| x.resolved_id == d.resolved_id) {
            discovered.push(d);
        }
    }
    if let (Some(entry), Some(resolved)) = (default_entry, &default_resolved)
        && !discovered.iter().any(|d| &d.resolved_id == resolved) {
            // The default row keeps its resolved id as the model id.
            discovered.insert(0, map_sdk_model(entry, Some(resolved)));
        }

    // One row per model: an alias such as `sonnet` and its `[1m]` variant both resolve to the
    // same family, and the standard-context row represents it.
    let mut used = vec![false; discovered.len()];
    fn take_family(family: &str, discovered: &[Discovered], used: &mut [bool]) -> Option<usize> {
        let matches: Vec<usize> = (0..discovered.len()).filter(|i| !used[*i] && claude_model_family(&discovered[*i].resolved_id) == family).collect();
        for i in &matches {
            used[*i] = true;
        }
        matches.iter().copied().find(|i| !discovered[*i].resolved_id.ends_with("[1m]")).or_else(|| matches.first().copied())
    }
    // A live row keeps its catalog row's default flag, so an answer without a `default` row
    // still selects the catalog default, not whichever row is first.
    let mut rows: Vec<Discovered> = vec![];
    for cat in CATALOG.iter() {
        match take_family(&claude_model_family(&cat.id), &discovered, &mut used) {
            Some(i) => {
                let d = &discovered[i];
                rows.push(Discovered { row: Row { is_default: cat.is_default, ..d.row.clone() }, resolved_id: d.resolved_id.clone() });
            }
            None => rows.push(Discovered { row: cat.clone(), resolved_id: cat.id.clone() }),
        }
    }
    for i in 0..discovered.len() {
        if used[i] {
            continue;
        }
        if let Some(j) = take_family(&claude_model_family(&discovered[i].resolved_id), &discovered, &mut used) {
            let d = &discovered[j];
            rows.push(Discovered { row: d.row.clone(), resolved_id: d.resolved_id.clone() });
        }
    }
    // A release the catalog does not know yet takes its tier's lead by version alone, and the
    // row it replaces moves down to the older generations.
    let mut merged = order_models(rows);

    let mut default_index = default_resolved.as_ref().and_then(|resolved| {
        merged.iter().position(|m| {
            &m.id == resolved || discovered.iter().any(|d| d.row.id == m.id && &d.resolved_id == resolved)
        })
    });
    if default_index.is_none() {
        default_index = merged.iter().position(|m| m.is_default);
    }
    let selected = default_index.unwrap_or(0);
    for (i, m) in merged.iter_mut().enumerate() {
        m.is_default = i == selected;
    }
    merged.iter().map(Row::to_model).collect()
}

/// Only the `applied` block of `get_settings` is read.
pub fn ultracode_available(settings: &Value) -> bool {
    settings.pointer("/applied/ultracodeAvailable").and_then(Value::as_bool) == Some(true)
}

pub fn ultracode_applied(settings: &Value) -> Option<bool> {
    settings.pointer("/applied").map(|a| a.get("ultracode").and_then(Value::as_bool) == Some(true))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn info(value: &str, resolved: &str, name: &str, desc: &str) -> Value {
        json!({"value": value, "resolvedModel": resolved, "displayName": name, "description": desc,
               "supportsEffort": true, "supportedEffortLevels": FULL_EFFORTS})
    }

    #[test]
    fn aliases_of_the_55_lineup_are_listed_once_in_tier_order() {
        let models = merge_claude_models(&[
            info("default", "claude-opus-5-5", "Default (recommended)", "Opus 5.5"),
            info("claude-fable-5-1[1m]", "claude-fable-5-1", "Fable", "Fable 5.1"),
            info("opus", "claude-opus-5-5", "Opus", "Opus 5.5"),
            info("sonnet", "claude-sonnet-5-5", "Sonnet", "Sonnet 5.5"),
            info("haiku", "claude-haiku-5-5", "Haiku", "Haiku 5.5"),
        ]);
        let got: Vec<(String, String, bool)> = models.iter().map(|m| (m.id.clone(), m.display_name.clone(), m.is_default)).collect();
        let want = [
            ("claude-fable-5-1[1m]", "Fable 5.1", false),
            ("opus", "Opus 5.5", true),
            ("sonnet", "Sonnet 5.5", false),
            ("haiku", "Haiku 5.5", false),
            ("claude-fable-5", "Fable 5", false),
            ("claude-opus-5", "Opus 5", false),
            ("claude-sonnet-5", "Sonnet 5", false),
            ("claude-opus-4-8", "Opus 4.8", false),
            ("claude-opus-4-7", "Opus 4.7", false),
            ("claude-opus-4-6", "Opus 4.6", false),
            ("claude-sonnet-4-6", "Sonnet 4.6", false),
            ("claude-opus-4-5", "Opus 4.5", false),
            ("claude-haiku-4-5", "Haiku 4.5", false),
        ];
        assert_eq!(got.iter().map(|(a, b, c)| (a.as_str(), b.as_str(), *c)).collect::<Vec<_>>(), want);
        assert_eq!(models.iter().find(|m| m.id == "haiku").unwrap().reasoning_efforts, FULL_EFFORTS);
    }

    #[test]
    fn catalog_default_and_ultracode() {
        let all = claude_models();
        assert_eq!(all.iter().filter(|m| m.is_default).count(), 1);
        let opus = with_ultracode(all[1].clone(), true);
        assert_eq!(opus.reasoning_efforts.last().map(String::as_str), Some("ultracode"));
        let haiku = with_ultracode(all.last().unwrap().clone(), true);
        assert!(haiku.reasoning_efforts.is_empty());
        assert_eq!(claude_effort_options(Some("ultracode")).unwrap(), (Some("xhigh".into()), Some(json!({"ultracode": true}))));
        assert!(claude_effort_options(Some("bogus")).is_err());
    }
}
