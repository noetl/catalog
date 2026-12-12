//! Bundles (design/unified-catalog.md §2.5, §2.8).

use std::collections::BTreeSet;

use serde::{Deserialize, Serialize};

use super::parts::{
    attr, check_derived, check_entity, from_json_body, invalid, json_body, new_entity,
    require_canonical, to_json, typed_path_name, ModelError, Parts,
};
use super::resource_types::BUNDLE;
use super::trust::SignatureRef;
use crate::ids::{CatalogPath, Digest, Revision};
use crate::lifecycle::{Lifecycle, VersionMeta, MEDIA_TYPE_BUNDLE};
use crate::{Attribute, AttributeValue};

/// The only bundle format (noetl/cli).
pub const BUNDLE_FORMAT: &str = "noetl-bundle/1";

/// The type segment of a bundle path: `<ns>/bundles/<name>`.
pub const BUNDLES_SEGMENT: &str = "bundles";

/// One playbook in a bundle.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct BundlePlaybook {
    pub path: CatalogPath,
    pub digest: Digest,
    /// Paths of the child playbooks it invokes.
    pub children: Vec<CatalogPath>,
}

/// What a bundle declares it needs. Sets, so the order is canonical.
#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct BundleCaps {
    pub tools: BTreeSet<String>,
    pub hosts: BTreeSet<String>,
}

/// A `noetl-bundle/1` bundle version (§2.5): resource type `bundle`, path
/// `<ns>/bundles/<name>`.
///
/// `signature` is recorded, **never verified here** (PR 18). When `meta` is
/// present: its `media_type` is [`MEDIA_TYPE_BUNDLE`]; if both carry them,
/// `signature.over` must equal `meta.manifest_digest` and `signature.publisher`
/// must equal `meta.publisher` — the version must not claim two manifests or two
/// signers.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Bundle {
    pub path: CatalogPath,
    pub revision: Revision,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub meta: Option<VersionMeta>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub lifecycle: Option<Lifecycle>,
    /// [`BUNDLE_FORMAT`].
    pub format: String,
    /// The entry playbook.
    pub entry: String,
    pub noetl_min: semver::Version,
    /// Unique by path.
    pub playbooks: Vec<BundlePlaybook>,
    pub capabilities: BundleCaps,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub signature: Option<SignatureRef>,
}

const PREFIX: &str = "sys.bundle.";
const IDENTITY: [&str; 4] = ["path", "revision", "meta", "lifecycle"];

impl Bundle {
    pub fn validate(&self) -> Result<(), ModelError> {
        typed_path_name(&self.path, BUNDLES_SEGMENT, "name")?;
        if self.format != BUNDLE_FORMAT {
            return invalid(
                "format",
                format!("'{}' is not '{BUNDLE_FORMAT}'", self.format),
            );
        }
        if self.entry.trim().is_empty() || self.entry.chars().any(char::is_control) {
            return invalid("entry", "must be non-empty");
        }
        let mut seen = BTreeSet::new();
        for p in &self.playbooks {
            if !seen.insert(&p.path) {
                return invalid("playbooks", format!("'{}' appears twice", p.path));
            }
        }
        for t in &self.capabilities.tools {
            if t.is_empty() || t.chars().any(|c| c.is_whitespace() || c.is_control()) {
                return invalid(
                    "capabilities.tools",
                    format!("'{t}' is empty or has whitespace"),
                );
            }
        }
        for h in &self.capabilities.hosts {
            if h.is_empty() || h.chars().any(|c| c.is_whitespace() || c.is_control()) {
                return invalid(
                    "capabilities.hosts",
                    format!("'{h}' is empty or has whitespace"),
                );
            }
        }
        if let Some(s) = &self.signature {
            s.validate()?;
        }
        if let Some(l) = &self.lifecycle {
            l.validate()?;
        }
        if let Some(m) = &self.meta {
            m.validate()?;
            if m.media_type != MEDIA_TYPE_BUNDLE {
                return invalid(
                    "meta.media_type",
                    format!("a bundle is '{MEDIA_TYPE_BUNDLE}', not '{}'", m.media_type),
                );
            }
            if let Some(s) = &self.signature {
                // §2.3: `publisher` and `manifest_digest` are set when signed.
                let Some(md) = &m.manifest_digest else {
                    return invalid("meta.manifest_digest", "a signed bundle must set it");
                };
                let Some(p) = &m.publisher else {
                    return invalid("meta.publisher", "a signed bundle must set it");
                };
                if *md != s.over {
                    return invalid(
                        "signature.over",
                        format!("signs {} but meta.manifest_digest is {md}", s.over),
                    );
                }
                if *p != s.publisher {
                    return invalid(
                        "signature.publisher",
                        format!("is {} but meta.publisher is {p}", s.publisher),
                    );
                }
            }
        }
        Ok(())
    }

    fn derived(&self) -> Vec<Attribute> {
        let mut v = vec![
            attr(
                "sys.bundle.format",
                AttributeValue::Text(self.format.clone()),
            ),
            attr("sys.bundle.entry", AttributeValue::Text(self.entry.clone())),
            attr(
                "sys.bundle.noetl_min",
                AttributeValue::Text(self.noetl_min.to_string()),
            ),
            attr(
                "sys.bundle.signed",
                AttributeValue::Flag(self.signature.is_some()),
            ),
        ];
        if let Some(s) = &self.signature {
            v.push(attr(
                "sys.bundle.publisher",
                AttributeValue::Text(s.publisher.to_string()),
            ));
        }
        v
    }

    pub fn to_parts(&self) -> Result<Parts, ModelError> {
        self.validate()?;
        let content = json_body(self, &IDENTITY)?;
        Ok(Parts {
            entity: new_entity(BUNDLE, &self.path, self.revision, content),
            attributes: self.derived(),
            relations: Vec::new(),
            meta: self.meta.clone(),
            lifecycle: self.lifecycle.clone(),
        })
    }

    pub fn from_parts(parts: &Parts) -> Result<Self, ModelError> {
        let c = check_entity(parts, BUNDLE)?;
        let b: Bundle = from_json_body(
            c.content,
            vec![
                ("path", to_json(&c.path)?),
                ("revision", to_json(&c.revision)?),
                ("meta", to_json(&parts.meta)?),
                ("lifecycle", to_json(&parts.lifecycle)?),
            ],
        )?;
        b.validate()?;
        require_canonical(&b, &IDENTITY, c.content)?;
        check_derived(parts, &[PREFIX], &b.derived())?;
        Ok(b)
    }
}
