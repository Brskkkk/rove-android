//! Roblox's published client fast flags, for the CoreScripts (core_scripts.rs).
//!
//! The CoreScripts choose their UI by fast flags (DataModel:GetFastFlag /
//! DefineFastFlag, settings():GetFFlag): the top bar, the in-game menu and
//! the chat each have older and newer variants. A Roblox client reads them
//! from Roblox's public client settings,
//! `https://clientsettingscdn.roblox.com/v2/settings/application/PCDesktopClient`
//! (no sign-in; `{"applicationSettings": {name: value}}`, values as strings):
//! `FFlag` / `DFFlag` "True" / "False", `FInt` / `DFInt`, `FString` /
//! `DFString`, `FLog` / `DFLog`, and `<name>_PlaceFilter` entries
//! "value;placeId;placeId…" that apply only in the listed places.
//!
//! Fetched only when Roblox's CoreScripts are on, kept in
//! `<data>/rustudio/client-flags/PCDesktopClient.json` and fetched again
//! once it is older than [`MAX_AGE`]; offline, the kept copy is used, and
//! with none the CoreScripts' own defaults stand. Rollout flags (per-mille
//! numbers such as `…RolloutPermille`) are read as the plain numbers they
//! are; where the engine itself buckets a user against one, rustudio treats
//! the user as in (estimate). Engine features (DataModel:GetEngineFeature)
//! are not in this document: they are built into each client.
//!
//! For tests, `<config>/rustudio/client-flags-override.json` ({name: value},
//! full names with their prefix, values as in the document) wins over the
//! fetched values.

use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::{Arc, RwLock};
use std::time::{Duration, SystemTime};

pub const URL: &str = "https://clientsettingscdn.roblox.com/v2/settings/application/PCDesktopClient";
/// How old the kept copy may get before Play fetches it again (Roblox's
/// clients ask at every launch; a day keeps rustudio from asking on every
/// Play while staying on the day's rollout).
pub const MAX_AGE: Duration = Duration::from_secs(24 * 60 * 60);

/// The flag kinds a lookup asks for: each has a plain and a D-prefixed name.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Kind {
    Flag,
    Int,
    Str,
}

impl Kind {
    fn prefixes(self) -> [&'static str; 2] {
        match self {
            Kind::Flag => ["FFlag", "DFFlag"],
            Kind::Int => ["FInt", "DFInt"],
            Kind::Str => ["FString", "DFString"],
        }
    }
}

/// The settings document, by full name.
#[derive(Default, Debug, Clone)]
pub struct Flags(HashMap<String, String>);

impl Flags {
    /// Reads `{"applicationSettings": {...}}` (or a bare `{name: value}`
    /// object, the override file's form).
    pub fn parse(bytes: &[u8]) -> Option<Flags> {
        let v: serde_json::Value = serde_json::from_slice(bytes).ok()?;
        let obj = v.get("applicationSettings").unwrap_or(&v).as_object()?;
        Some(Flags(
            obj.iter()
                .filter_map(|(k, v)| {
                    let s = match v {
                        serde_json::Value::String(s) => s.clone(),
                        serde_json::Value::Bool(b) => if *b { "True".into() } else { "False".into() },
                        serde_json::Value::Number(n) => n.to_string(),
                        _ => return None,
                    };
                    Some((k.clone(), s))
                })
                .collect(),
        ))
    }

    pub fn len(&self) -> usize {
        self.0.len()
    }

    pub fn is_empty(&self) -> bool {
        self.0.is_empty()
    }

    /// The raw value of flag `name` (without its prefix) of `kind` in place
    /// `place_id`: a `_PlaceFilter` entry naming the place first, then the
    /// plain entry; the plain prefix before the D one.
    pub fn raw(&self, kind: Kind, name: &str, place_id: i64) -> Option<&str> {
        for prefix in kind.prefixes() {
            if let Some(f) = self.0.get(&format!("{prefix}{name}_PlaceFilter")) {
                let mut parts = f.split(';');
                let value = parts.next().unwrap_or("");
                if parts.any(|p| p.trim().parse::<i64>().ok() == Some(place_id)) {
                    return Some(value);
                }
            }
        }
        kind.prefixes().iter().find_map(|p| self.0.get(&format!("{p}{name}")).map(String::as_str))
    }

    pub fn flag(&self, name: &str, place_id: i64) -> Option<bool> {
        match self.raw(Kind::Flag, name, place_id)?.trim().to_ascii_lowercase().as_str() {
            "true" => Some(true),
            "false" => Some(false),
            _ => None,
        }
    }

    pub fn int(&self, name: &str, place_id: i64) -> Option<i64> {
        self.raw(Kind::Int, name, place_id)?.trim().parse().ok()
    }

    pub fn string(&self, name: &str, place_id: i64) -> Option<String> {
        self.raw(Kind::Str, name, place_id).map(str::to_string)
    }

    fn merge(&mut self, other: Flags) {
        self.0.extend(other.0);
    }
}

static CURRENT: RwLock<Option<Arc<Flags>>> = RwLock::new(None);

/// The flags loaded for this Play (none before `load`).
pub fn current() -> Option<Arc<Flags>> {
    CURRENT.read().ok()?.clone()
}

fn cache_file() -> PathBuf {
    crate::paths::data().join("rustudio/client-flags/PCDesktopClient.json")
}

fn override_file() -> PathBuf {
    crate::paths::config().join("rustudio/client-flags-override.json")
}

/// Loads the flags for a Play with Roblox's CoreScripts: the kept copy when
/// fresh, else a fetch (kept on success), else the kept copy however old;
/// then the override file. Returns a line for Output.
pub fn load() -> String {
    let file = cache_file();
    let age = std::fs::metadata(&file).and_then(|m| m.modified()).ok().and_then(|t| SystemTime::now().duration_since(t).ok());
    let mut note;
    let mut flags = match age {
        Some(a) if a < MAX_AGE => {
            note = format!("kept copy, {} min old", a.as_secs() / 60);
            std::fs::read(&file).ok().and_then(|b| Flags::parse(&b))
        }
        _ => match fetch() {
            Ok(bytes) => {
                if let Some(dir) = file.parent() {
                    let _ = std::fs::create_dir_all(dir);
                }
                let _ = std::fs::write(&file, &bytes);
                note = "fetched".to_string();
                Flags::parse(&bytes)
            }
            Err(e) => {
                note = format!("fetch failed ({e}), kept copy");
                std::fs::read(&file).ok().and_then(|b| Flags::parse(&b))
            }
        },
    }
    .unwrap_or_else(|| {
        note = "none: the CoreScripts' defaults".to_string();
        Flags::default()
    });
    if let Some(o) = std::fs::read(override_file()).ok().and_then(|b| Flags::parse(&b)) {
        note.push_str(&format!(", {} overridden", o.len()));
        flags.merge(o);
    }
    let n = flags.len();
    if let Ok(mut c) = CURRENT.write() {
        *c = Some(Arc::new(flags));
    }
    format!("Roblox client flags: {n} ({note})")
}

fn fetch() -> Result<Vec<u8>, String> {
    let agent: ureq::Agent = ureq::Agent::config_builder()
        .timeout_global(Some(Duration::from_secs(10)))
        .user_agent(concat!("rustudio/", env!("CARGO_PKG_VERSION")))
        .build()
        .into();
    crate::studio_content::get(&agent, URL, None)
}

#[cfg(test)]
mod tests {
    use super::*;

    const FIXTURE: &str = r#"{"applicationSettings": {
        "FFlagTopBarUseNewBadge": "True",
        "DFFlagOnlyDynamic": "False",
        "FFlagFiltered": "False",
        "FFlagFiltered_PlaceFilter": "True;1818;920587237",
        "DFIntSomeRolloutPermille": "250",
        "FStringGreeting": "hello;world",
        "FIntNotANumber": "x"
    }}"#;

    #[test]
    fn reads_plain_dynamic_and_place_filtered_flags() {
        let f = Flags::parse(FIXTURE.as_bytes()).unwrap();
        assert_eq!(f.flag("TopBarUseNewBadge", 1), Some(true));
        // The D-prefixed name answers when the plain one is missing.
        assert_eq!(f.flag("OnlyDynamic", 1), Some(false));
        // A place filter applies only in its places.
        assert_eq!(f.flag("Filtered", 1818), Some(true));
        assert_eq!(f.flag("Filtered", 920587237), Some(true));
        assert_eq!(f.flag("Filtered", 1), Some(false));
        assert_eq!(f.int("SomeRolloutPermille", 1), Some(250));
        // (a string keeps its semicolons: only _PlaceFilter entries split)
        assert_eq!(f.string("Greeting", 1).as_deref(), Some("hello;world"));
        assert_eq!(f.int("NotANumber", 1), None);
        assert_eq!(f.flag("Missing", 1), None);
    }

    #[test]
    fn the_override_form_is_a_bare_object_and_wins() {
        let mut f = Flags::parse(FIXTURE.as_bytes()).unwrap();
        f.merge(Flags::parse(br#"{"FFlagTopBarUseNewBadge": false, "FIntExtra": 3}"#).unwrap());
        assert_eq!(f.flag("TopBarUseNewBadge", 1), Some(false));
        assert_eq!(f.int("Extra", 1), Some(3));
    }
}

/// The document's full name for a flag the user typed: `FFlagX`, `DFIntY`,
/// or a bare `X` with `kind` choosing `F`/`DF` + `Flag`/`Int`/`String`/`Log`.
fn full_name(kind: Kind, typed: &str) -> Result<String, String> {
    let t = typed.trim();
    if t.is_empty() {
        return Err("empty flag name".into());
    }
    if !t.chars().all(|c| c.is_ascii_alphanumeric() || c == '_') {
        return Err(format!("'{t}' is not a flag name"));
    }
    let stems = ["Flag", "Int", "String"];
    // Already in the document's shape: DFFlagX / FFlagX / DFIntX / FIntX / …
    for stem in stems {
        for prefix in ["DF", "F"] {
            let head = format!("{prefix}{stem}");
            if t.starts_with(&head) {
                return Ok(t.to_string());
            }
        }
    }
    let stem = match kind {
        Kind::Flag => "Flag",
        Kind::Int => "Int",
        Kind::Str => "String",
    };
    Ok(format!("F{stem}{t}"))
}

/// Add or replace one flag in the user's override file (the in-app FFlag
/// editor), then apply it to the running client's table at once: `current()`
/// answers the new value before the next frame, with no relaunch.
///
/// `value` is `True`/`False` for a flag, digits for an int, anything for a
/// string or log level. Returns the full name written, so the editor can show
/// `FFlagFooBar = True` and not just `FooBar`.
pub fn set_override(kind: Kind, typed: &str, value: &str) -> Result<String, String> {
    let full = full_name(kind, typed)?;
    let (text, json): (&str, serde_json::Value) = match kind {
        Kind::Flag => {
            let b = match value.trim().to_ascii_lowercase().as_str() {
                "true" | "1" | "yes" | "on" => "True",
                "false" | "0" | "no" | "off" => "False",
                other => return Err(format!("'{other}' is not a flag value (True or False)")),
            };
            (b, serde_json::Value::String(b.into()))
        }
        Kind::Int => {
            let n: i64 = value.trim().parse().map_err(|_| format!("'{value}' is not an integer"))?;
            (value.trim(), serde_json::Value::Number(n.into()))
        }
        Kind::Str => (value, serde_json::Value::String(value.to_string())),
    };
    let file = override_file();
    let mut map: serde_json::Map<String, serde_json::Value> = std::fs::read(&file)
        .ok()
        .and_then(|b| serde_json::from_slice(&b).ok())
        .unwrap_or_default();
    map.insert(full.clone(), json);
    if let Some(dir) = file.parent() {
        std::fs::create_dir_all(dir).map_err(|e| format!("{}: {e}", dir.display()))?;
    }
    let body = serde_json::to_string_pretty(&map).map_err(|e| e.to_string())?;
    std::fs::write(&file, body).map_err(|e| format!("{}: {e}", file.display()))?;

    // The live table: merge one entry, copying when another holder (a Play
    // reading flags, a CoreScript) still shares the Arc.
    if let Some(mut cur) = CURRENT.write().ok() {
        if let Some(arc) = cur.as_mut() {
            let one = serde_json::json!({ "applicationSettings": { full.clone(): text } });
            let mut entry = Flags::parse(one.to_string().as_bytes());
            if let (Some(m), Some(mut e)) = (std::sync::Arc::get_mut(arc), entry.take()) {
                m.merge(e);
            } else if let Some(mut e) = entry {
                let mut fresh = (**arc).clone();
                fresh.merge(e);
                *arc = Arc::new(fresh);
            }
        }
    }
    Ok(full)
}

/// Every flag the user has overridden, as (full name, value text), for the
/// editor's list.
pub fn overrides() -> Vec<(String, String)> {
    std::fs::read(override_file())
        .ok()
        .and_then(|b| serde_json::from_slice::<serde_json::Map<String, serde_json::Value>>(&b).ok())
        .map(|m| {
            m.into_iter()
                .map(|(k, v)| {
                    (k, match v { serde_json::Value::String(s) => s, other => other.to_string() })
                })
                .collect()
        })
        .unwrap_or_default()
}
