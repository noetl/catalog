//! **Namespace authorization for scoped tokens** (ADR-5; roadmap PR 21).
//!
//! [`crate::TOKEN_NAMESPACES_ENV`] (`CATALOG_TOKEN_NAMESPACES`) is a strict JSON object
//! mapping a scope name — `"read-sensitive"`, `"publish"`, `"admin"` — to an array of
//! canonical namespaces, or to `["*"]` for every namespace:
//!
//! ```json
//! {"publish": ["muno", "travel"], "admin": ["*"], "read-sensitive": ["muno"]}
//! ```
//!
//! * Unset or blank: no grants at all.
//! * A **configured scoped token with no entry may touch no namespace** (fail closed);
//!   `"*"` must be written explicitly, and alone in its array.
//! * Refused at startup (a fixed message naming the variable, never the value): not
//!   a JSON object; an unknown key (`"internal"` included: the internal token is
//!   unrestricted, owner sign-off); a duplicate key; a value that is not an array of
//!   strings; a duplicate namespace; `"*"` with anything else; a namespace that is
//!   not canonical; and `system` (any case: the reserved namespace is written only by
//!   internal seeding, so it can never be granted).
//!
//! A namespace is **canonical** when `CatalogPath::parse("<ns>/x")` accepts it and
//! its `namespace()` is exactly `<ns>`: [`catalog_model::CatalogPath`] is the sole
//! canonicalizer. Checks compare `namespace()` of a parsed path **exactly** — never a
//! string prefix — so `MUNO/x`, `Muno/x`, `muno /x`, a full-width or zero-width
//! spelling are all different namespaces (or refused paths), never `muno`.

use std::collections::BTreeSet;

use catalog_model::ids::SYSTEM_NAMESPACE;
use catalog_model::CatalogPath;
use serde::de::{Deserializer, MapAccess, Visitor};
use serde::Deserialize;

use crate::auth::AuthClass;
use crate::StartupError;

/// What one scope may touch.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub enum Grant {
    /// No entry: no namespace (fail closed).
    #[default]
    Nothing,
    /// `["*"]`: every namespace (the reserved `system` namespace is still refused by
    /// the store, for every scope).
    Every,
    /// Exactly these canonical namespaces.
    Only(BTreeSet<String>),
}

/// The parsed [`crate::TOKEN_NAMESPACES_ENV`]: one [`Grant`] per scoped class.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct NamespaceGrants {
    read_sensitive: Grant,
    publish: Grant,
    admin: Grant,
}

fn error(message: &'static str) -> StartupError {
    StartupError::new(crate::TOKEN_NAMESPACES_ENV, message)
}

/// The raw object, in document order, duplicates kept (a `BTreeMap` would silently
/// keep only the last of two equal keys).
struct Entries(Vec<(String, serde_json::Value)>);

impl<'de> Deserialize<'de> for Entries {
    fn deserialize<D: Deserializer<'de>>(d: D) -> Result<Self, D::Error> {
        struct V;
        impl<'de> Visitor<'de> for V {
            type Value = Entries;
            fn expecting(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
                f.write_str("a JSON object")
            }
            fn visit_map<A: MapAccess<'de>>(self, mut map: A) -> Result<Entries, A::Error> {
                let mut out = Vec::new();
                while let Some((k, v)) = map.next_entry::<String, serde_json::Value>()? {
                    out.push((k, v));
                }
                Ok(Entries(out))
            }
        }
        d.deserialize_map(V)
    }
}

/// Whether `ns` is a canonical namespace ([`CatalogPath`] is the canonicalizer).
pub fn is_canonical_namespace(ns: &str) -> bool {
    CatalogPath::parse(&format!("{ns}/x")).is_ok_and(|p| p.namespace() == ns)
}

impl NamespaceGrants {
    /// No grants: every scoped token may touch no namespace.
    pub fn none() -> Self {
        Self::default()
    }

    /// Parse the variable's value strictly (module docs). `None` or blank is
    /// [`Self::none`].
    pub fn from_env_value(value: Option<&str>) -> Result<Self, StartupError> {
        match value.map(str::trim) {
            None | Some("") => Ok(Self::none()),
            Some(text) => Self::parse(text),
        }
    }

    /// Parse a JSON document strictly (module docs).
    pub fn parse(text: &str) -> Result<Self, StartupError> {
        let Entries(entries) = serde_json::from_str(text).map_err(|_| {
            error("must be a JSON object mapping scope names to arrays of namespaces")
        })?;
        let mut grants = Self::none();
        let mut seen: BTreeSet<&'static str> = BTreeSet::new();
        for (key, value) in &entries {
            let class = match key.as_str() {
                "read-sensitive" => AuthClass::ReadSensitive,
                "publish" => AuthClass::Publish,
                "admin" => AuthClass::Admin,
                _ => {
                    return Err(error(
                        "has a key that is not a scope name (read-sensitive, publish, admin)",
                    ))
                }
            };
            if !seen.insert(class.label()) {
                return Err(error("names the same scope twice"));
            }
            let grant = parse_grant(value)?;
            match class {
                AuthClass::ReadSensitive => grants.read_sensitive = grant,
                AuthClass::Publish => grants.publish = grant,
                AuthClass::Admin => grants.admin = grant,
                AuthClass::Internal => {}
            }
        }
        Ok(grants)
    }

    /// The grant of a scoped class; the internal class has none (it is unrestricted).
    pub fn grant(&self, class: AuthClass) -> &Grant {
        match class {
            AuthClass::ReadSensitive => &self.read_sensitive,
            AuthClass::Publish => &self.publish,
            AuthClass::Admin => &self.admin,
            AuthClass::Internal => &Grant::Every,
        }
    }

    /// Whether `class` may touch `namespace` (compared exactly). The internal token
    /// is unrestricted (owner sign-off).
    pub fn allows(&self, class: AuthClass, namespace: &str) -> bool {
        match self.grant(class) {
            Grant::Every => true,
            Grant::Nothing => false,
            Grant::Only(set) => set.contains(namespace),
        }
    }

    /// Whether `class` may touch the namespace of a **parsed** path.
    pub fn permits(&self, class: AuthClass, path: &CatalogPath) -> bool {
        self.allows(class, path.namespace())
    }

    /// Whether `class` holds the explicit `"*"` grant (or is the internal class).
    pub fn has_every(&self, class: AuthClass) -> bool {
        matches!(self.grant(class), Grant::Every)
    }

    /// Whether `class` has an entry at all (used for a startup warning).
    pub fn has_entry(&self, class: AuthClass) -> bool {
        !matches!(self.grant(class), Grant::Nothing)
    }
}

fn parse_grant(value: &serde_json::Value) -> Result<Grant, StartupError> {
    let Some(items) = value.as_array() else {
        return Err(error("maps a scope to something other than an array"));
    };
    let mut names: BTreeSet<String> = BTreeSet::new();
    let mut every = false;
    for item in items {
        let Some(ns) = item.as_str() else {
            return Err(error("has a namespace that is not a string"));
        };
        if ns == "*" {
            every = true;
            continue;
        }
        if ns.eq_ignore_ascii_case(SYSTEM_NAMESPACE) {
            return Err(error("grants the reserved `system` namespace"));
        }
        if !is_canonical_namespace(ns) {
            return Err(error("has a namespace that is not canonical"));
        }
        if !names.insert(ns.to_string()) {
            return Err(error("lists the same namespace twice for one scope"));
        }
    }
    match (every, names.is_empty(), items.len()) {
        (true, true, 1) => Ok(Grant::Every),
        (true, _, _) => Err(error("uses \"*\" together with other entries")),
        (false, true, _) => Ok(Grant::Nothing),
        (false, false, _) => Ok(Grant::Only(names)),
    }
}

/// The namespace a search prefix `q` names, when `q` is a canonical path prefix:
/// `muno` or `muno/...` whose first segment is a canonical namespace and whose whole
/// text parses as (part of) a canonical path. `None` otherwise — a caller must then
/// treat the prefix as naming **no** authorized namespace.
pub fn namespace_of_prefix(q: &str) -> Option<String> {
    let path = if q.contains('/') {
        CatalogPath::parse(q).ok()?
    } else {
        CatalogPath::parse(&format!("{q}/x")).ok()?
    };
    Some(path.namespace().to_string())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_valid_map_parses() {
        let g = NamespaceGrants::parse(
            r#"{"publish":["muno","travel"],"admin":["*"],"read-sensitive":[]}"#,
        )
        .expect("valid");
        assert!(g.allows(AuthClass::Publish, "muno"));
        assert!(!g.allows(AuthClass::Publish, "MUNO"));
        assert!(!g.allows(AuthClass::Publish, "other"));
        assert!(g.has_every(AuthClass::Admin));
        assert!(!g.allows(AuthClass::ReadSensitive, "muno"));
        assert!(g.allows(AuthClass::Internal, "anything"));
    }

    #[test]
    fn startup_errors_never_echo_the_value() {
        for bad in [
            "[]",
            "not json",
            r#"{"internal":["*"]}"#,
            r#"{"writer":["muno"]}"#,
            r#"{"publish":"muno"}"#,
            r#"{"publish":[1]}"#,
            r#"{"publish":["muno","muno"]}"#,
            r#"{"publish":["*","muno"]}"#,
            r#"{"publish":["*","*"]}"#,
            r#"{"publish":["system"]}"#,
            r#"{"publish":["System"]}"#,
            r#"{"publish":["mu no"]}"#,
            r#"{"publish":["muno/x"]}"#,
            r#"{"publish":["ｍｕｎｏ"]}"#,
            "{\"publish\":[\"mu\u{200b}no\"]}",
            r#"{"publish":[""]}"#,
            r#"{"publish":[".."]}"#,
            r#"{"publish":["muno"],"publish":["travel"]}"#,
        ] {
            let e = NamespaceGrants::parse(bad).expect_err(bad);
            let shown = e.to_string();
            assert!(shown.contains("CATALOG_TOKEN_NAMESPACES"), "{shown}");
            for needle in ["muno", "travel", "writer", "System", "ｍｕｎｏ"] {
                assert!(!shown.contains(needle), "{bad}: {shown}");
            }
        }
    }

    #[test]
    fn prefixes_resolve_to_their_canonical_namespace_or_nothing() {
        assert_eq!(namespace_of_prefix("muno").as_deref(), Some("muno"));
        assert_eq!(namespace_of_prefix("muno/x").as_deref(), Some("muno"));
        assert_eq!(
            namespace_of_prefix("travel/muno/x").as_deref(),
            Some("travel")
        );
        assert_eq!(namespace_of_prefix("MUNO/x").as_deref(), Some("MUNO"));
        for bad in [
            "muno/../travel/x",
            "./muno/x",
            "muno//x",
            "muno /x",
            "ｍｕｎｏ/x",
        ] {
            assert_eq!(namespace_of_prefix(bad), None, "{bad}");
        }
        assert_eq!(namespace_of_prefix("mu\u{200b}no/x"), None);
        assert_eq!(namespace_of_prefix("muno%2Fx"), None);
    }
}
