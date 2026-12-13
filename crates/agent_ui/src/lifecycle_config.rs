//! CPZed: the shared lifecycle config (LC), Rust reader.
//!
//! Reads `~/.config/cpzed/lifecycle.json` (design: `designs/thread-lifecycle.md`
//! section 11), validates it against `script/cpzed/lifecycle.schema.json` (the
//! same file the Python supervisor loader uses), merges
//! defaults < file < `machines.<this host>` < OFF file, keeps the LAST GOOD
//! config when the file is unparsable or has an unknown `version`, and writes
//! `~/.config/cpzed/lifecycle.effective.json` on every load so `--status` can
//! read it without IPC.
//!
//! Reloading: an fs watcher on the config dir (see [`init`]) plus a re-stat of
//! the file's mtime/length once per thread poll (`thread.poll_s`), which is the
//! fallback when the watcher does not fire for that directory.
//!
//! Everything path-related takes a `home`, so tests use a temp dir and never
//! the real `~/.config` or `~/.claude`.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, SystemTime};

use fs::Fs;
use futures::StreamExt as _;
use gpui::{App, AsyncApp, Global};
use parking_lot::Mutex;
use serde_json::{Map, Value, json};

const SCHEMA: &str = include_str!("../../../script/cpzed/lifecycle.schema.json");
const SUPPORTED_VERSION: i64 = 1;

/// `<home>/.config/cpzed/lifecycle.json`.
pub fn config_path(home: &Path) -> PathBuf {
    home.join(".config").join("cpzed").join("lifecycle.json")
}

/// `<home>/.config/cpzed/lifecycle.effective.json`.
pub fn effective_path(home: &Path) -> PathBuf {
    home.join(".config")
        .join("cpzed")
        .join("lifecycle.effective.json")
}

/// `<home>/.claude/cpzed-lifecycle/OFF`: forces `enabled: false`.
pub fn off_path(home: &Path) -> PathBuf {
    home.join(".claude").join("cpzed-lifecycle").join("OFF")
}

/// Built-in defaults: the accepted values of design section 11.2. A golden
/// test keeps this equal to the defaults in `lifecycle.schema.json`.
pub fn defaults() -> Value {
    json!({
        "version": 1,
        "enabled": true,
        "dry_run": false,
        "hosts": {
            "studio": "Jonathans-Mac-Studio.local",
            "mbp": "Jonathans-MacBook-Pro.local"
        },
        "supervisor": { "enabled": true, "interval_s": 60, "runner": "launchd" },
        "restart": {
            "enabled": true,
            "scope": "keep-list",
            "prefixes": ["cpzed-"],
            "max_restarts": 3,
            "window_min": 60,
            "backoff_s": [60, 300, 900],
            "verify_after_s": 90,
            "load_gate": 12,
            "prefix_max_age_min": 60
        },
        "thread": {
            "poll_s": 5,
            "stale_debounce_polls": 2,
            "on_stopped": "close",
            "on_manual_detach": "leave",
            "manual_detach_reattach_after_s": 30,
            "reattach_backoff_s": [5, 30, 120],
            "reattach_max_tries": 3,
            "link_lost_reattach": true
        },
        "mirror": {
            "enabled": true,
            "source": "studio",
            "direction": "one-way",
            "interval_s": 60,
            "scope": "all",
            "prefixes": [],
            "max_writes_per_pass": 10,
            "unreachable_backoff_min": [1, 5, 15],
            "order": true,
            "sync_config": true
        },
        "badges": { "heal": true, "grace_polls": 3 },
        "deliverables": { "row_chip": true },
        "titles": { "follow_session_name": true },
        "stop": { "timeout_s": 10, "verify_s": 5 },
        "close_stale": { "min_stale_s": 120, "boot_grace_s": 600, "skip_keep_list": true },
        "stale_marker": "source-sets",
        "remote_poll_s": 15,
        "machines": {
            "mbp": {
                "supervisor": { "enabled": false },
                "restart": { "enabled": false }
            }
        }
    })
}

fn schema() -> Value {
    serde_json::from_str(SCHEMA).expect("lifecycle.schema.json is valid JSON")
}

/// Default value of a schema node (objects: the tree of their children).
pub fn schema_defaults(node: &Value) -> Value {
    match node.get("properties").and_then(Value::as_object) {
        Some(props) => Value::Object(
            props
                .iter()
                .map(|(key, child)| (key.clone(), schema_defaults(child)))
                .collect(),
        ),
        None => node.get("default").cloned().unwrap_or(Value::Null),
    }
}

fn is_integer(value: &Value) -> bool {
    value.is_i64() || value.is_u64()
}

/// Error text for `value` against a leaf/array/map schema node, if invalid.
fn check_value(node: &Value, value: &Value, path: &str) -> Option<String> {
    match node.get("type").and_then(Value::as_str) {
        Some("boolean") => {
            (!value.is_boolean()).then(|| format!("{path}: expected boolean, got {value}"))
        }
        Some("integer") => {
            if !is_integer(value) {
                return Some(format!("{path}: expected integer, got {value}"));
            }
            let number = value.as_i64().unwrap_or(i64::MAX);
            if let Some(min) = node.get("minimum").and_then(Value::as_i64)
                && number < min
            {
                return Some(format!("{path}: {number} is below the minimum {min}"));
            }
            if let Some(max) = node.get("maximum").and_then(Value::as_i64)
                && number > max
            {
                return Some(format!("{path}: {number} is above the maximum {max}"));
            }
            if let Some(allowed) = node.get("enum").and_then(Value::as_array)
                && !allowed.contains(value)
            {
                return Some(format!("{path}: {value} is not one of {allowed:?}"));
            }
            None
        }
        Some("string") => {
            let Some(text) = value.as_str() else {
                return Some(format!("{path}: expected string, got {value}"));
            };
            if node
                .get("x-not-implemented")
                .and_then(Value::as_array)
                .is_some_and(|list| list.iter().any(|item| item.as_str() == Some(text)))
            {
                return Some(format!("{path}: {text:?} is not implemented"));
            }
            if let Some(allowed) = node.get("enum").and_then(Value::as_array)
                && !allowed.iter().any(|item| item.as_str() == Some(text))
            {
                return Some(format!("{path}: {text:?} is not one of {allowed:?}"));
            }
            None
        }
        Some("array") => {
            let Some(items) = value.as_array() else {
                return Some(format!("{path}: expected array, got {value}"));
            };
            let min = node.get("minItems").and_then(Value::as_u64).unwrap_or(0);
            if (items.len() as u64) < min {
                return Some(format!("{path}: needs at least {min} item(s)"));
            }
            let item_node = node.get("items").cloned().unwrap_or(Value::Null);
            items
                .iter()
                .enumerate()
                .find_map(|(n, item)| check_value(&item_node, item, &format!("{path}[{n}]")))
        }
        Some("object") => {
            let Some(map) = value.as_object() else {
                return Some(format!("{path}: expected object, got {value}"));
            };
            let sub = node.get("additionalProperties")?;
            map.iter()
                .find_map(|(key, item)| check_value(sub, item, &format!("{path}.{key}")))
        }
        _ => None,
    }
}

/// Keep only the valid keys of one layer; list errors and warnings.
fn validate_layer(
    node: &Value,
    data: &Value,
    path: &str,
    errors: &mut Vec<String>,
    warnings: &mut Vec<String>,
    skip: &[&str],
) -> Map<String, Value> {
    let mut out = Map::new();
    let Some(map) = data.as_object() else {
        let shown = if path.is_empty() { "<root>" } else { path };
        errors.push(format!("{shown}: expected object, got {data}"));
        return out;
    };
    let props = node.get("properties").and_then(Value::as_object);
    for (key, value) in map {
        let full = if path.is_empty() {
            key.clone()
        } else {
            format!("{path}.{key}")
        };
        if skip.contains(&key.as_str()) {
            continue;
        }
        let Some(child) = props.and_then(|props| props.get(key)) else {
            warnings.push(format!("{full}: unknown key ignored"));
            continue;
        };
        if child.get("properties").is_some() {
            let sub = validate_layer(child, value, &full, errors, warnings, &[]);
            if !sub.is_empty() {
                out.insert(key.clone(), Value::Object(sub));
            }
        } else if let Some(error) = check_value(child, value, &full) {
            errors.push(error);
        } else {
            out.insert(key.clone(), value.clone());
        }
    }
    out
}

/// Apply `layer` over `base`, recording `source` for each key set.
fn overlay(
    base: &mut Map<String, Value>,
    sources: &mut BTreeMap<String, String>,
    layer: &Map<String, Value>,
    source: &str,
    prefix: &str,
) {
    for (key, value) in layer {
        let full = if prefix.is_empty() {
            key.clone()
        } else {
            format!("{prefix}.{key}")
        };
        if let (Some(layer_map), Some(Value::Object(base_map))) =
            (value.as_object(), base.get_mut(key))
            && full != "hosts"
        {
            overlay(base_map, sources, layer_map, source, &full);
            continue;
        }
        base.insert(key.clone(), value.clone());
        sources.insert(full.clone(), source.to_string());
        if value.is_object() {
            let nested = format!("{full}.");
            sources.retain(|key, _| !key.starts_with(&nested));
        }
    }
}

/// Merge `over` into `base`: objects recursively, everything else replaced.
fn deep_merge(base: &mut Value, over: &Value) {
    match (base, over) {
        (Value::Object(base), Value::Object(over)) => {
            for (key, value) in over {
                match base.get_mut(key) {
                    Some(existing) => deep_merge(existing, value),
                    None => {
                        base.insert(key.clone(), value.clone());
                    }
                }
            }
        }
        (base, over) => *base = over.clone(),
    }
}

fn collect_leaves(tree: &Map<String, Value>, prefix: &str, out: &mut Vec<String>) {
    for (key, value) in tree {
        let full = if prefix.is_empty() {
            key.clone()
        } else {
            format!("{prefix}.{key}")
        };
        match value {
            Value::Object(map) if full != "hosts" && full != "machines" => {
                collect_leaves(map, &full, out)
            }
            _ => out.push(full),
        }
    }
}

fn normalize_host(name: &str) -> String {
    let name = name.trim().to_lowercase();
    name.strip_suffix(".local").unwrap_or(&name).to_string()
}

/// The key of `hosts` whose value is `hostname` (case-insensitive, `.local`
/// optional).
pub fn match_host(hosts: &Value, hostname: &str) -> Option<String> {
    let want = normalize_host(hostname);
    if want.is_empty() {
        return None;
    }
    hosts
        .as_object()?
        .iter()
        .find_map(|(name, value)| (normalize_host(value.as_str()?) == want).then(|| name.clone()))
}

/// One load of the config: every effective value with its source.
#[derive(Debug, Clone, PartialEq)]
pub struct Loaded {
    pub effective: Value,
    /// Dotted key -> `default | file | machine | OFF`.
    pub sources: BTreeMap<String, String>,
    pub errors: Vec<String>,
    pub warnings: Vec<String>,
    /// Unparsable file or unknown `version`: callers keep their last good config.
    pub unusable: bool,
    pub off: bool,
    pub host: Option<String>,
}

/// Load the config under `home` for the machine named `hostname`.
/// Missing file = defaults. Pure apart from reading files.
pub fn load(home: &Path, hostname: &str) -> Loaded {
    let schema = schema();
    let path = config_path(home);
    let mut effective = schema_defaults(&schema);
    let mut sources = BTreeMap::new();
    let mut errors = Vec::new();
    let mut warnings = Vec::new();
    let mut unusable = false;
    let mut host = None;
    let mut file_layer = Map::new();
    let mut machines = effective["machines"].clone();
    let mut machines_from_file = false;
    let mut hosts_from_file: Option<Value> = None;

    match std::fs::read(&path) {
        Ok(raw) => {
            let doc = serde_json::from_slice::<Value>(&raw)
                .map_err(|error| error.to_string())
                .and_then(|doc| {
                    if doc.is_object() {
                        Ok(doc)
                    } else {
                        Err("top level is not an object".to_string())
                    }
                });
            match doc {
                Err(error) => {
                    errors.push(format!(
                        "{}: unparsable ({error}); doing nothing",
                        path.display()
                    ));
                    unusable = true;
                }
                Ok(doc) => {
                    let version = doc
                        .get("version")
                        .cloned()
                        .unwrap_or(json!(SUPPORTED_VERSION));
                    // Strictly the integer 1 (not 1.0, not true): the Python loader agrees.
                    if version.as_i64() != Some(SUPPORTED_VERSION) {
                        errors.push(format!(
                            "{}: unknown version {version} (supported: {SUPPORTED_VERSION}); doing nothing",
                            path.display()
                        ));
                        unusable = true;
                    } else {
                        file_layer = validate_layer(
                            &schema,
                            &doc,
                            "",
                            &mut errors,
                            &mut warnings,
                            &["machines"],
                        );
                        // `hosts` and `machines` MERGE over the defaults (the
                        // default `machines.mbp` restart-disable survives a
                        // file that only adds other entries).
                        if let Some(value) = file_layer.remove("hosts") {
                            let mut merged = effective["hosts"].clone();
                            deep_merge(&mut merged, &value);
                            hosts_from_file = Some(merged);
                        }
                        if let Some(value) = doc.get("machines") {
                            match check_value(&schema["properties"]["machines"], value, "machines")
                            {
                                Some(error) => errors.push(error),
                                None => {
                                    deep_merge(&mut machines, value);
                                    machines_from_file = true;
                                }
                            }
                        }
                    }
                }
            }
        }
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
        Err(error) => {
            errors.push(format!(
                "{}: unreadable ({error}); doing nothing",
                path.display()
            ));
            unusable = true;
        }
    }

    if unusable {
        effective = schema_defaults(&schema);
        machines = effective["machines"].clone();
        machines_from_file = false;
        hosts_from_file = None;
        file_layer.clear();
    }
    let mut leaves = Vec::new();
    collect_leaves(effective.as_object().expect("object"), "", &mut leaves);
    for key in leaves {
        sources.insert(key, "default".to_string());
    }
    if !unusable {
        let base = effective.as_object_mut().expect("object");
        overlay(base, &mut sources, &file_layer, "file", "");
        base.insert("machines".into(), machines.clone());
        if machines_from_file {
            sources.insert("machines".into(), "file".into());
        }
        if let Some(hosts) = hosts_from_file {
            base.insert("hosts".into(), hosts);
            sources.insert("hosts".into(), "file".into());
        }
        host = match_host(&effective["hosts"], hostname);
        if let Some(name) = &host
            && let Some(machine) = machines.get(name)
        {
            let layer = validate_layer(
                &schema,
                machine,
                &format!("machines.{name}"),
                &mut errors,
                &mut warnings,
                &["machines", "version"],
            );
            let base = effective.as_object_mut().expect("object");
            overlay(base, &mut sources, &layer, "machine", "");
        }
    }
    let off = off_path(home).exists();
    if off {
        effective["enabled"] = json!(false);
        sources.insert("enabled".into(), "OFF".into());
    }
    Loaded {
        effective,
        sources,
        errors,
        warnings,
        unusable,
        off,
        host,
    }
}

/// What a lifecycle-stopped session does to its thread (`thread.on_stopped`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum OnStopped {
    Close,
    Marker,
}

/// What a plain manual detach of a still-live session does
/// (`thread.on_manual_detach`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum OnManualDetach {
    Leave,
    Reattach,
}

/// The values the thread side reads (L1 marking, L2 reattach).
#[derive(Debug, Clone, PartialEq)]
pub struct Settings {
    pub enabled: bool,
    pub dry_run: bool,
    pub poll: Duration,
    pub stale_debounce_polls: u32,
    pub on_stopped: OnStopped,
    pub on_manual_detach: OnManualDetach,
    pub manual_detach_reattach_after: Duration,
    /// Wait before try N+1 (the last entry repeats). Never empty.
    pub reattach_backoff: Vec<Duration>,
    pub reattach_max_tries: u32,
    /// `badges.heal`: follow the successor job of a dead attach target.
    pub badges_heal: bool,
    /// `badges.grace_polls`: polls the last badges stay with no successor.
    pub badges_grace_polls: u32,
    /// `titles.follow_session_name`: an attach thread's uncustomised title
    /// follows a rename of its session.
    pub titles_follow_session_name: bool,
    /// `deliverables.row_chip`: the task chip on terminal thread rows.
    pub deliverables_row_chip: bool,
    /// `stop.timeout_s`: how long `claude stop` may take (`--agent-stop`).
    pub stop_timeout: Duration,
    /// `stop.verify_s`: how long to wait for the stopped row to disappear.
    pub stop_verify: Duration,
    /// `close_stale.min_stale_s`: how long a mark must have been held before
    /// `--agent-close-stale` closes the thread.
    pub close_stale_min_stale: Duration,
    /// `close_stale.boot_grace_s`: host uptime before it closes anything.
    pub close_stale_boot_grace: Duration,
    /// `close_stale.skip_keep_list`: leave keep-listed sessions that have no
    /// stop record to the supervisor.
    pub close_stale_skip_keep_list: bool,
}

impl Settings {
    pub fn from_effective(effective: &Value) -> Self {
        let fallback = defaults();
        let number = |section: &str, key: &str| -> u64 {
            effective[section][key]
                .as_u64()
                .or_else(|| fallback[section][key].as_u64())
                .unwrap_or(1)
        };
        Self {
            enabled: effective["enabled"].as_bool().unwrap_or(true),
            dry_run: effective["dry_run"].as_bool().unwrap_or(false),
            poll: Duration::from_secs(number("thread", "poll_s").max(1)),
            stale_debounce_polls: number("thread", "stale_debounce_polls").clamp(1, 100) as u32,
            on_stopped: match effective["thread"]["on_stopped"].as_str() {
                Some("marker") => OnStopped::Marker,
                _ => OnStopped::Close,
            },
            on_manual_detach: match effective["thread"]["on_manual_detach"].as_str() {
                Some("reattach") => OnManualDetach::Reattach,
                _ => OnManualDetach::Leave,
            },
            manual_detach_reattach_after: Duration::from_secs(number(
                "thread",
                "manual_detach_reattach_after_s",
            )),
            reattach_backoff: {
                let list: Vec<Duration> = effective["thread"]["reattach_backoff_s"]
                    .as_array()
                    .map(|items| {
                        items
                            .iter()
                            .filter_map(Value::as_u64)
                            .map(Duration::from_secs)
                            .collect()
                    })
                    .unwrap_or_default();
                if list.is_empty() {
                    vec![
                        Duration::from_secs(5),
                        Duration::from_secs(30),
                        Duration::from_secs(120),
                    ]
                } else {
                    list
                }
            },
            reattach_max_tries: number("thread", "reattach_max_tries").min(100) as u32,
            badges_heal: effective["badges"]["heal"].as_bool().unwrap_or(true),
            badges_grace_polls: number("badges", "grace_polls").min(1000) as u32,
            titles_follow_session_name: effective["titles"]["follow_session_name"]
                .as_bool()
                .unwrap_or(true),
            deliverables_row_chip: effective["deliverables"]["row_chip"]
                .as_bool()
                .unwrap_or(true),
            stop_timeout: Duration::from_secs(number("stop", "timeout_s")),
            stop_verify: Duration::from_secs(number("stop", "verify_s")),
            close_stale_min_stale: Duration::from_secs(number("close_stale", "min_stale_s")),
            close_stale_boot_grace: Duration::from_secs(number("close_stale", "boot_grace_s")),
            close_stale_skip_keep_list: effective["close_stale"]["skip_keep_list"]
                .as_bool()
                .unwrap_or(true),
        }
    }
}

impl Default for Settings {
    fn default() -> Self {
        Self::from_effective(&defaults())
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct Stamp {
    modified: Option<SystemTime>,
    len: u64,
}

fn stamp(path: &Path) -> Option<Stamp> {
    let meta = std::fs::metadata(path).ok()?;
    Some(Stamp {
        modified: meta.modified().ok(),
        len: meta.len(),
    })
}

/// The loaded config with its last-good fallback and change detection.
pub struct LifecycleConfig {
    home: PathBuf,
    hostname: Option<String>,
    /// `None` until the first load.
    seen: Option<(Option<Stamp>, bool)>,
    last_good: Option<Loaded>,
    settings: Settings,
}

impl LifecycleConfig {
    /// `hostname`: `None` resolves the machine's own name on first load.
    pub fn new(home: PathBuf, hostname: Option<String>) -> Self {
        Self {
            home,
            hostname,
            seen: None,
            last_good: None,
            settings: Settings::default(),
        }
    }

    pub fn settings(&self) -> Settings {
        self.settings.clone()
    }

    /// Reload when the file changed since the last look (or on the first
    /// call). Returns whether a load happened. Blocking: call off the UI thread.
    pub fn refresh(&mut self) -> bool {
        // The OFF file is re-checked on every refresh, not only the config's stamp.
        let now = (
            stamp(&config_path(&self.home)),
            off_path(&self.home).exists(),
        );
        if self.seen == Some(now) {
            return false;
        }
        self.seen = Some(now);
        self.reload();
        true
    }

    /// Load unconditionally (the fs watcher fired).
    pub fn reload(&mut self) {
        let hostname = self.hostname.get_or_insert_with(own_hostname).clone();
        let loaded = load(&self.home, &hostname);
        let shown = if loaded.unusable {
            // Keep the last good config; defaults when there never was one.
            let mut kept = self.last_good.clone().unwrap_or_else(|| Loaded {
                effective: schema_defaults(&schema()),
                sources: BTreeMap::new(),
                errors: Vec::new(),
                warnings: Vec::new(),
                unusable: false,
                off: false,
                host: None,
            });
            kept.errors = loaded.errors.clone();
            kept.warnings = loaded.warnings.clone();
            kept.unusable = true;
            if loaded.off {
                kept.effective["enabled"] = json!(false);
                kept.sources.insert("enabled".into(), "OFF".into());
                kept.off = true;
            }
            kept
        } else {
            self.last_good = Some(loaded.clone());
            loaded
        };
        self.settings = Settings::from_effective(&shown.effective);
        if let Err(error) = write_effective(&self.home, &shown) {
            log::warn!("lifecycle config: cannot write the effective file: {error}");
        }
        for error in &shown.errors {
            log::warn!("lifecycle config: {error}");
        }
    }
}

/// `lifecycle.effective.json`: what CPZed is using now, for `--status`.
fn write_effective(home: &Path, loaded: &Loaded) -> std::io::Result<()> {
    let path = effective_path(home);
    if let Some(dir) = path.parent() {
        std::fs::create_dir_all(dir)?;
    }
    let body = json!({
        "effective": loaded.effective,
        "sources": loaded.sources,
        "errors": loaded.errors,
        "warnings": loaded.warnings,
        "using_last_good": loaded.unusable,
        "off": loaded.off,
        "host": loaded.host,
    });
    let tmp = path.with_extension("json.tmp");
    std::fs::write(&tmp, serde_json::to_vec_pretty(&body)?)?;
    std::fs::rename(&tmp, &path)
}

fn own_hostname() -> String {
    // Blocking is fine: only called from the background refresh.
    futures::executor::block_on(util::command::new_command("hostname").output())
        .ok()
        .and_then(|out| String::from_utf8(out.stdout).ok())
        .map(|name| name.trim().to_string())
        .unwrap_or_default()
}

struct GlobalLifecycleConfig(Arc<Mutex<LifecycleConfig>>);

impl Global for GlobalLifecycleConfig {}

/// Install the global config for `home` (the real home in the app).
pub fn init_with(home: PathBuf, hostname: Option<String>, cx: &mut App) {
    cx.set_global(GlobalLifecycleConfig(Arc::new(Mutex::new(
        LifecycleConfig::new(home, hostname),
    ))));
}

/// Test helper: install the global for a temp `home` and load it now.
#[cfg(test)]
pub fn install_for_test(home: &Path, cx: &mut App) {
    init_with(home.to_path_buf(), Some("test-host".into()), cx);
    reload_for_test(cx);
}

/// Test helper: re-stat and reload the installed global synchronously.
#[cfg(test)]
pub fn reload_for_test(cx: &mut App) {
    let config = cx.global::<GlobalLifecycleConfig>().0.clone();
    config.lock().reload();
}

/// The current settings: defaults when nothing was installed.
pub fn settings(cx: &App) -> Settings {
    cx.try_global::<GlobalLifecycleConfig>()
        .map(|global| global.0.lock().settings())
        .unwrap_or_default()
}

/// Re-stat the file and reload on change (background), then the settings.
pub async fn refresh(cx: &mut AsyncApp) -> Settings {
    let Some(config) = cx.update(|cx| {
        cx.try_global::<GlobalLifecycleConfig>()
            .map(|g| g.0.clone())
    }) else {
        return Settings::default();
    };
    cx.background_executor()
        .spawn(async move {
            let mut config = config.lock();
            config.refresh();
            config.settings()
        })
        .await
}

/// App start: install the global for the real home and watch the config dir.
/// The mtime re-stat in the poll loop covers a dir the watcher cannot watch.
pub fn init(fs: Arc<dyn Fs>, cx: &mut App) {
    let home = paths::home_dir().clone();
    init_with(home.clone(), None, cx);
    let dir = config_path(&home)
        .parent()
        .map(Path::to_path_buf)
        .unwrap_or_default();
    cx.spawn(async move |cx| {
        // Only a directory that exists can be watched; otherwise rely on the poll.
        if !fs.is_dir(&dir).await {
            return;
        }
        let (mut events, _watcher) = fs.watch(&dir, Duration::from_millis(250)).await;
        while events.next().await.is_some() {
            refresh(cx).await;
        }
    })
    .detach();
}

#[cfg(test)]
mod tests {
    //! Every test uses a temp HOME: never the real `~/.config` or `~/.claude`.
    use super::*;

    const STUDIO: &str = "Jonathans-Mac-Studio.local";
    const MBP: &str = "Jonathans-MacBook-Pro.local";

    fn home() -> tempfile::TempDir {
        tempfile::tempdir().unwrap()
    }

    fn write(home: &Path, text: &str) {
        let path = config_path(home);
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(path, text).unwrap();
    }

    fn off(home: &Path) {
        let path = off_path(home);
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(path, "").unwrap();
    }

    /// Golden: the Rust defaults equal the schema's defaults, so the Python
    /// and Rust readers cannot drift.
    #[test]
    fn rust_defaults_equal_schema_defaults() {
        assert_eq!(defaults(), schema_defaults(&schema()));
    }

    #[test]
    fn default_settings_keep_todays_l1_behaviour() {
        let settings = Settings::default();
        assert!(settings.enabled && !settings.dry_run);
        assert!(settings.titles_follow_session_name);
        assert!(settings.deliverables_row_chip);
        assert_eq!(settings.poll, crate::terminal_attention::POLL_INTERVAL);
        assert_eq!(
            settings.stale_debounce_polls,
            u32::from(crate::terminal_lifecycle::DEBOUNCE_POLLS)
        );
    }

    #[test]
    fn missing_file_is_defaults() {
        let home = home();
        let loaded = load(home.path(), STUDIO);
        assert_eq!(loaded.effective, defaults());
        assert!(!loaded.unusable && loaded.errors.is_empty());
        assert_eq!(loaded.sources["thread.poll_s"], "default");
    }

    #[test]
    fn file_over_default() {
        let home = home();
        write(
            home.path(),
            r#"{"version":1,"thread":{"poll_s":9},"dry_run":true}"#,
        );
        let loaded = load(home.path(), STUDIO);
        assert_eq!(loaded.effective["thread"]["poll_s"], 9);
        assert_eq!(loaded.sources["thread.poll_s"], "file");
        assert_eq!(loaded.sources["dry_run"], "file");
        assert_eq!(loaded.sources["thread.stale_debounce_polls"], "default");
        assert_eq!(loaded.effective["thread"]["stale_debounce_polls"], 2);
    }

    #[test]
    fn machine_over_file() {
        let home = home();
        write(
            home.path(),
            r#"{"thread":{"poll_s":9},"machines":{"mbp":{"thread":{"poll_s":20}}}}"#,
        );
        let mbp = load(home.path(), MBP);
        assert_eq!(mbp.host.as_deref(), Some("mbp"));
        assert_eq!(mbp.effective["thread"]["poll_s"], 20);
        assert_eq!(mbp.sources["thread.poll_s"], "machine");
        let studio = load(home.path(), STUDIO);
        assert_eq!(studio.effective["thread"]["poll_s"], 9);
        assert_eq!(studio.sources["thread.poll_s"], "file");
        let other = load(home.path(), "elsewhere.local");
        assert_eq!(other.host, None);
        assert_eq!(other.effective["thread"]["poll_s"], 9);
        // Case and the `.local` suffix do not matter.
        assert_eq!(
            load(home.path(), "JONATHANS-MACBOOK-PRO").host.as_deref(),
            Some("mbp")
        );
    }

    #[test]
    fn default_machines_section_applies_to_the_mbp() {
        let home = home();
        let loaded = load(home.path(), MBP);
        assert_eq!(loaded.effective["supervisor"]["enabled"], false);
        assert_eq!(loaded.sources["supervisor.enabled"], "machine");
    }

    #[test]
    fn off_file_beats_file_and_machine() {
        let home = home();
        write(
            home.path(),
            r#"{"enabled":true,"machines":{"studio":{"enabled":true}}}"#,
        );
        off(home.path());
        let loaded = load(home.path(), STUDIO);
        assert_eq!(loaded.effective["enabled"], false);
        assert_eq!(loaded.sources["enabled"], "OFF");
        assert!(loaded.off);
        assert!(!Settings::from_effective(&loaded.effective).enabled);
    }

    #[test]
    fn bad_values_fall_back_and_are_listed() {
        let home = home();
        write(
            home.path(),
            r#"{"thread":{"poll_s":"fast","stale_debounce_polls":4,"on_stopped":"explode"},
                "mirror":{"direction":"two-way","interval_s":3,"max_writes_per_pass":51},
                "restart":{"backoff_s":[]}}"#,
        );
        let loaded = load(home.path(), STUDIO);
        let eff = &loaded.effective;
        assert_eq!(eff["thread"]["poll_s"], 5);
        assert_eq!(eff["thread"]["stale_debounce_polls"], 4);
        assert_eq!(eff["thread"]["on_stopped"], "close");
        assert_eq!(eff["mirror"]["direction"], "one-way");
        assert_eq!(eff["mirror"]["interval_s"], 60);
        assert_eq!(eff["mirror"]["max_writes_per_pass"], 10);
        assert_eq!(eff["restart"]["backoff_s"], json!([60, 300, 900]));
        assert_eq!(loaded.sources["thread.poll_s"], "default");
        let text = loaded.errors.join("\n");
        for key in [
            "thread.poll_s",
            "thread.on_stopped",
            "mirror.direction",
            "mirror.interval_s",
            "mirror.max_writes_per_pass",
            "restart.backoff_s",
        ] {
            assert!(text.contains(key), "{key} missing from {text}");
        }
        assert!(text.contains("not implemented"));
        assert!(!loaded.unusable);
    }

    #[test]
    fn bool_is_not_an_integer_and_unknown_keys_warn() {
        let home = home();
        write(home.path(), r#"{"thread":{"poll_s":true},"surprise":1}"#);
        let loaded = load(home.path(), STUDIO);
        assert_eq!(loaded.effective["thread"]["poll_s"], 5);
        assert_eq!(loaded.errors.len(), 1);
        assert_eq!(loaded.warnings.len(), 1);
    }

    #[test]
    fn bad_machine_value_is_dropped_and_listed() {
        let home = home();
        write(
            home.path(),
            r#"{"thread":{"poll_s":9},"machines":{"studio":{"thread":{"poll_s":0}}}}"#,
        );
        let loaded = load(home.path(), STUDIO);
        assert_eq!(loaded.effective["thread"]["poll_s"], 9);
        assert!(
            loaded
                .errors
                .iter()
                .any(|e| e.contains("machines.studio.thread.poll_s"))
        );
    }

    #[test]
    fn unparsable_or_unknown_version_is_unusable() {
        let home = home();
        for text in [
            "{ not json",
            "[1,2]",
            r#"{"version":2,"thread":{"poll_s":9}}"#,
        ] {
            write(home.path(), text);
            let loaded = load(home.path(), STUDIO);
            assert!(loaded.unusable, "{text}");
            assert_eq!(loaded.effective, defaults(), "{text}");
            assert!(!loaded.errors.is_empty());
        }
    }

    /// Unparsable file or unknown version: the last good config stays in use
    /// (defaults when there was none); a later good file replaces it.
    #[test]
    fn keeps_last_good_and_writes_the_effective_file() {
        let home = home();
        let mut config = LifecycleConfig::new(home.path().to_path_buf(), Some(STUDIO.into()));
        // No file: defaults, effective file written.
        assert!(config.refresh());
        assert_eq!(config.settings(), Settings::default());
        assert!(!config.refresh(), "unchanged file is not reloaded");
        let written: Value =
            serde_json::from_slice(&std::fs::read(effective_path(home.path())).unwrap()).unwrap();
        assert_eq!(written["effective"], defaults());
        assert_eq!(written["using_last_good"], false);
        // Garbage with no good config yet: defaults.
        write(home.path(), "{ broken");
        assert!(config.refresh());
        assert_eq!(config.settings(), Settings::default());
        // Good file.
        write(
            home.path(),
            r#"{"thread":{"poll_s":9,"stale_debounce_polls":3}}"#,
        );
        assert!(config.refresh());
        assert_eq!(config.settings().poll, Duration::from_secs(9));
        // Garbage again: last good kept, error recorded.
        write(home.path(), r#"{"version":7}"#);
        assert!(config.refresh());
        assert_eq!(config.settings().poll, Duration::from_secs(9));
        assert_eq!(config.settings().stale_debounce_polls, 3);
        let written: Value =
            serde_json::from_slice(&std::fs::read(effective_path(home.path())).unwrap()).unwrap();
        assert_eq!(written["effective"]["thread"]["poll_s"], 9);
        assert_eq!(written["using_last_good"], true);
        assert!(written["errors"][0].as_str().unwrap().contains("version"));
        // Removing the file means defaults again.
        std::fs::remove_file(config_path(home.path())).unwrap();
        assert!(config.refresh());
        assert_eq!(config.settings(), Settings::default());
    }

    /// Creating or removing the OFF file takes effect on the next refresh even
    /// though lifecycle.json itself did not change.
    #[test]
    fn off_file_is_rechecked_on_every_refresh() {
        let home = home();
        let mut config = LifecycleConfig::new(home.path().to_path_buf(), Some(STUDIO.into()));
        write(home.path(), "{}");
        config.refresh();
        assert!(config.settings().enabled);
        assert!(!config.refresh());
        off(home.path());
        assert!(config.refresh());
        assert!(!config.settings().enabled);
        std::fs::remove_file(off_path(home.path())).unwrap();
        assert!(config.refresh());
        assert!(config.settings().enabled);
    }

    /// A file with `machines` / `hosts` merges over the defaults: the default
    /// MBP restart-disable survives, and the default hosts stay.
    #[test]
    fn machines_and_hosts_merge_over_defaults() {
        let home = home();
        write(
            home.path(),
            r#"{"hosts":{"box":"box.local"},
                "machines":{"box":{"thread":{"poll_s":7}},"mbp":{"restart":{"max_restarts":5}}}}"#,
        );
        let mbp = load(home.path(), MBP);
        assert_eq!(
            mbp.effective["restart"]["enabled"], false,
            "default survives"
        );
        assert_eq!(mbp.effective["supervisor"]["enabled"], false);
        assert_eq!(mbp.effective["restart"]["max_restarts"], 5);
        assert_eq!(mbp.effective["hosts"]["studio"], STUDIO);
        assert_eq!(mbp.effective["hosts"]["box"], "box.local");
        assert_eq!(mbp.sources["hosts"], "file");
        assert_eq!(load(home.path(), "box").effective["thread"]["poll_s"], 7);
    }

    #[test]
    fn version_must_be_the_integer_one() {
        let home = home();
        for text in [
            r#"{"version":1.0}"#,
            r#"{"version":true}"#,
            r#"{"version":"1"}"#,
            r#"{"version":0}"#,
        ] {
            write(home.path(), text);
            assert!(load(home.path(), STUDIO).unusable, "{text}");
        }
        write(home.path(), r#"{"version":1}"#);
        assert!(!load(home.path(), STUDIO).unusable);
    }

    #[test]
    fn off_file_applies_even_while_the_config_is_unusable() {
        let home = home();
        let mut config = LifecycleConfig::new(home.path().to_path_buf(), Some(STUDIO.into()));
        write(home.path(), "garbage");
        off(home.path());
        config.refresh();
        assert!(!config.settings().enabled);
    }

    #[test]
    fn schema_documents_every_default_key() {
        // Every leaf of the defaults has a schema node (no key is untyped).
        fn walk(node: &Value, value: &Value, path: &str) {
            if let Some(props) = node.get("properties").and_then(Value::as_object) {
                for (key, child) in props {
                    walk(child, &value[key.as_str()], &format!("{path}.{key}"));
                }
            } else {
                assert!(node.get("type").is_some(), "{path} has no type");
                assert!(!value.is_null(), "{path} has no default");
            }
        }
        walk(&schema(), &defaults(), "");
    }
}
