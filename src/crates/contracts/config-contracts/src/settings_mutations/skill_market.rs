//! The marketplace editor only sees whether a token is configured on its host.
use crate::SkillMarketSource;
use serde::{Deserialize, Serialize};
use std::collections::HashSet;

pub const SOURCES_PATH: &str = "app.skill_market.sources";

/// Shared by the editor and the actual marketplace clients. Environment
/// overrides are resolved only when making a request.
pub fn deployment_root(value: &str) -> Result<String, String> {
    let url = url::Url::parse(value.trim()).map_err(|_| "Invalid marketplace URL")?;
    if !matches!(url.scheme(), "http" | "https")
        || url.host_str().is_none()
        || !url.username().is_empty()
        || url.password().is_some()
        || url.query().is_some()
        || url.fragment().is_some()
    {
        return Err("Marketplace URL must be an HTTP(S) deployment root without credentials, query or fragment".into());
    }
    Ok(url.as_str().trim_end_matches('/').into())
}

pub fn same_deployment(source: &SkillMarketSource, provider: &str, url: &str) -> bool {
    source.provider == provider
        && matches!((deployment_root(&source.url), deployment_root(url)), (Ok(a), Ok(b)) if a == b)
}

#[derive(Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
struct SourceView {
    id: String,
    name: String,
    provider: String,
    url: String,
    enabled: bool,
    has_token: bool,
}

fn source_views(sources: &[SkillMarketSource]) -> Vec<SourceView> {
    sources
        .iter()
        .map(|source| SourceView {
            id: source.id.clone(),
            name: source.name.clone(),
            provider: source.provider.clone(),
            url: source.url.clone(),
            enabled: source.enabled,
            has_token: !source.api_token.is_empty(),
        })
        .collect()
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
pub struct SkillMarketSettings {
    sources: Vec<SourceView>,
    new_source: SourceEdit,
}

impl SkillMarketSettings {
    pub fn new(sources: &[SkillMarketSource]) -> Self {
        let defaults = SkillMarketSource::default();
        Self {
            sources: source_views(sources),
            new_source: SourceEdit {
                id: None,
                name: String::new(),
                provider: defaults.provider,
                url: String::new(),
                enabled: defaults.enabled,
                api_token: None,
            },
        }
    }
}

#[derive(Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
struct SourceEdit {
    #[serde(skip_serializing_if = "Option::is_none")]
    id: Option<String>,
    name: String,
    provider: String,
    url: String,
    enabled: bool,
    /// Omitted keeps the host's current token. An explicit empty string clears it.
    #[serde(skip_serializing)]
    api_token: Option<String>,
}

#[derive(Deserialize)]
pub struct SetSkillMarketSourcesRequest {
    expected: Vec<SourceView>,
    sources: Vec<SourceEdit>,
}

#[derive(Serialize)]
#[serde(tag = "status", rename_all = "camelCase")]
pub enum SkillMarketSaveResult {
    Saved { settings: SkillMarketSettings },
    Conflict,
    InvalidUrl { index: usize },
    InvalidProvider { index: usize },
    ConfirmToken { index: usize },
}

impl SetSkillMarketSourcesRequest {
    /// Apply the whole edit under the config lock. A concurrent sync must
    /// never silently lose a source or copy a token to a different endpoint.
    pub fn apply(
        self,
        current: &mut Vec<SkillMarketSource>,
        mut mint_id: impl FnMut() -> String,
    ) -> SkillMarketSaveResult {
        use SkillMarketSaveResult::*;
        if source_views(current) != self.expected {
            return Conflict;
        }
        let mut next = Vec::with_capacity(self.sources.len());
        let mut ids = HashSet::new();
        for (index, edit) in self.sources.into_iter().enumerate() {
            let existing = match &edit.id {
                Some(id) => match current.iter().find(|source| source.id == *id) {
                    Some(source) if ids.insert(id.clone()) => Some(source),
                    _ => return Conflict,
                },
                None => None,
            };
            if !matches!(edit.provider.as_str(), "skills-sh" | "skillhub")
                && !existing.is_some_and(|source| source.provider == edit.provider)
            {
                return InvalidProvider { index };
            }
            let Ok(url) = deployment_root(&edit.url) else {
                return InvalidUrl { index };
            };
            let api_token = match (edit.api_token, existing) {
                (Some(token), _) => token.trim().to_owned(),
                (None, Some(source)) if !source.api_token.is_empty() => {
                    if !same_deployment(source, &edit.provider, &url) {
                        return ConfirmToken { index };
                    }
                    source.api_token.clone()
                }
                _ => String::new(),
            };
            let name = edit.name.trim();
            next.push(SkillMarketSource {
                id: edit.id.unwrap_or_else(&mut mint_id),
                name: if name.is_empty() {
                    url.clone()
                } else {
                    name.into()
                },
                provider: edit.provider,
                url,
                enabled: edit.enabled,
                api_token,
            });
        }
        *current = next;
        Saved {
            settings: SkillMarketSettings::new(current),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::{json, to_value};

    #[test]
    fn skill_market_rejects_invalid_urls_atomically_and_requires_explicit_token_changes() {
        let mut sources = vec![SkillMarketSource {
            api_token: "stored".into(),
            ..Default::default()
        }];
        let expected = to_value(source_views(&sources)).unwrap();
        let mut edit = json!({"expected": expected, "sources": [expected[0], {
            "name": "Internal", "provider": "skills-sh", "enabled": false
        }]});
        let apply = |edit: &serde_json::Value, sources: &mut Vec<SkillMarketSource>| {
            serde_json::from_value::<SetSkillMarketSourcesRequest>(edit.clone())
                .unwrap()
                .apply(sources, || "new".into())
        };
        edit["sources"][0]["name"] = json!("Renamed");
        for url in [
            "",
            "file:///tmp/test",
            "https://u:p@a",
            "https://a?q=1",
            "https://a#x",
        ] {
            edit["sources"][1]["url"] = json!(url);
            assert!(matches!(
                apply(&edit, &mut sources),
                SkillMarketSaveResult::InvalidUrl { index: 1 }
            ));
            assert_eq!(to_value(source_views(&sources)).unwrap(), expected);
        }
        edit["sources"][1]["url"] = json!("http://localhost:8080/hub");
        edit["sources"][0]["url"] = json!("https://new.example");
        assert!(matches!(
            apply(&edit, &mut sources),
            SkillMarketSaveResult::ConfirmToken { index: 0 }
        ));
        assert_eq!(sources[0].api_token, "stored");
        edit["sources"][0]["apiToken"] = json!("");
        assert!(matches!(
            apply(&edit, &mut sources),
            SkillMarketSaveResult::Saved { .. }
        ));
        assert_eq!(sources[0].id, "skills-sh");
        assert!(sources[0].api_token.is_empty());
        assert_eq!(sources[1].id, "new");
        assert!(!sources[1].enabled);
    }
}
