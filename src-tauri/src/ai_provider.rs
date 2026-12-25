//! Shared profile resolution for adjudication, assistant, explanations and routines.
//! Secret material crosses IPC only on write, never through settings or a DTO.
use crate::credentials;
use serde::{Deserialize, Serialize};
use sift_store::{AiProfile, AiSettings, AiWireApi};

const INVALID: &str = "err.aiHeadersInvalid";
const STORAGE: &str = "err.aiCredentials";

#[derive(Deserialize, Serialize)]
pub struct HeaderInput {
    name: String,
    // Null means retain the saved value for exactly this endpoint and name.
    value: Option<String>,
}

#[derive(Deserialize, Serialize)]
struct HeaderFile {
    endpoint: String,
    fields: Vec<HeaderInput>,
}

impl HeaderFile {
    #[cfg(feature = "remote-ai")]
    fn pairs(&self) -> impl Iterator<Item = (&str, &str)> {
        self.fields.iter().map(|field| {
            (
                field.name.as_str(),
                field.value.as_deref().unwrap_or_default(),
            )
        })
    }

    fn read(profile: &AiProfile) -> Result<Option<Self>, String> {
        let account = credentials::headers_account(&profile.id);
        let raw = credentials::token_result(&account).map_err(|_| STORAGE)?;
        raw.map(|s| serde_json::from_str::<Self>(&s).map_err(|_| STORAGE.to_string()))
            .transpose()
    }

    fn resolve(
        endpoint: String,
        mut fields: Vec<HeaderInput>,
        previous: Option<Self>,
    ) -> Result<Self, String> {
        let previous = previous.filter(|saved| saved.endpoint == endpoint);
        for field in &mut fields {
            if field.value.is_none() {
                field.value = previous
                    .as_ref()
                    .and_then(|saved| {
                        saved
                            .fields
                            .iter()
                            .find(|old| old.name.eq_ignore_ascii_case(&field.name))
                    })
                    .and_then(|old| old.value.clone());
            }
        }
        let file = Self { endpoint, fields };
        file.validate()?;
        Ok(file)
    }

    #[cfg(feature = "remote-ai")]
    fn validate(&self) -> Result<(), String> {
        sift_analyze::remote::custom_headers(self.pairs()).map_err(|_| INVALID.to_string())?;
        Ok(())
    }

    #[cfg(not(feature = "remote-ai"))]
    fn validate(&self) -> Result<(), String> {
        Err("err.aiNotConfigured".into())
    }
}

pub fn endpoint(raw: &str, provider: &str, wire: AiWireApi) -> String {
    if wire == AiWireApi::Chat {
        return crate::analyze::normalize_endpoint_for(raw, provider);
    }
    let raw = raw.trim();
    if raw.is_empty() || wire == AiWireApi::Anthropic {
        return raw.to_owned();
    }
    let (path, query) = raw.split_at(raw.find(['?', '#']).unwrap_or(raw.len()));
    let path = path.trim_end_matches('/');
    if path.to_ascii_lowercase().ends_with("/responses") {
        return format!("{path}{query}");
    }
    let base = path.strip_suffix("/chat/completions").unwrap_or(path);
    format!("{base}/responses{query}")
}

pub fn validate_endpoint(endpoint: &str, key_mode: bool) -> Result<(), String> {
    let url = tauri::Url::parse(endpoint).map_err(|_| "err.aiEndpointRequired")?;
    let local = matches!(url.host_str(), Some("localhost" | "127.0.0.1" | "[::1]"));
    if !url.username().is_empty()
        || url.password().is_some()
        || url.host_str().is_none()
        || !(url.scheme() == "https" || url.scheme() == "http" && (key_mode || local))
    {
        return Err("err.aiEndpointRequired".into());
    }
    Ok(())
}

fn load_headers(profile: &AiProfile) -> Result<HeaderFile, String> {
    let file = HeaderFile::read(profile)?
        .filter(|file| file.endpoint == profile.endpoint)
        .ok_or(INVALID)?;
    file.validate()?;
    Ok(file)
}

fn api_key(ai: &AiSettings, profile: &AiProfile) -> Result<Option<String>, String> {
    if let Some(key) = ai.profile_key_from_env(profile) {
        return Ok(Some(key));
    }
    let key =
        credentials::token_result(&credentials::account_for(&profile.id)).map_err(|_| STORAGE)?;
    if key.is_none() && profile.id == "default" {
        return credentials::token_result(credentials::legacy_account())
            .map_err(|_| STORAGE.into());
    }
    Ok(key)
}

/// Header names and readiness are the entire public credential surface.
pub fn status(ai: &AiSettings, profile: &AiProfile) -> (bool, Vec<String>) {
    if profile.requires_openai_auth {
        (matches!(api_key(ai, profile), Ok(Some(_))), Vec::new())
    } else if let Ok(file) = load_headers(profile) {
        (
            true,
            file.fields.into_iter().map(|field| field.name).collect(),
        )
    } else {
        (false, Vec::new())
    }
}

pub fn save(
    profile: &AiProfile,
    previous: Option<&AiProfile>,
    token: Option<&str>,
    fields: Vec<HeaderInput>,
) -> Result<(), String> {
    let headers = credentials::headers_account(&profile.id);
    let key = credentials::account_for(&profile.id);
    if !profile.requires_openai_auth {
        if token.is_some() {
            return Err(INVALID.into());
        }
        let old = if fields.iter().any(|field| field.value.is_none()) {
            previous
                .filter(|p| !p.requires_openai_auth)
                .map(HeaderFile::read)
                .transpose()?
                .flatten()
        } else {
            None
        };
        let file = HeaderFile::resolve(profile.endpoint.clone(), fields, old)?;
        let raw = serde_json::to_string(&file).map_err(|_| STORAGE)?;
        credentials::set_token(&headers, &raw).map_err(|_| STORAGE)?;
    } else {
        if !fields.is_empty() {
            return Err(INVALID.into());
        }
        if let Some(value) = token.map(str::trim).filter(|value| !value.is_empty()) {
            credentials::set_token(&key, value).map_err(|_| STORAGE)?;
        }
        credentials::delete_token(&headers).map_err(|_| STORAGE)?;
    }
    if !profile.requires_openai_auth
        || token.is_some_and(|s| s.trim().is_empty())
        || (previous.is_none() && token.is_none())
    {
        credentials::delete_token(&key).map_err(|_| STORAGE)?;
        if profile.id == "default" {
            credentials::delete_token(credentials::legacy_account()).map_err(|_| STORAGE)?;
        }
    }
    Ok(())
}

#[cfg(feature = "remote-ai")]
pub fn config(ai: &AiSettings) -> Result<sift_analyze::LlmConfig, String> {
    use sift_analyze::{LlmConfig, Protocol};
    if !ai.is_usable() {
        return Err("err.aiNotConfigured".into());
    }
    let profile = ai.active().ok_or("err.aiNotConfigured")?;
    let wire = profile.protocol();
    let endpoint = endpoint(&profile.endpoint, &profile.provider, wire);
    validate_endpoint(&endpoint, profile.requires_openai_auth)?;
    let mut config = LlmConfig::new(&profile.provider, endpoint, &profile.model, "")
        .with_protocol(match wire {
            AiWireApi::Chat => Protocol::OpenAi,
            AiWireApi::Responses => Protocol::Responses,
            AiWireApi::Anthropic => Protocol::Anthropic,
        })
        .with_language(&ai.language)
        .with_batch_size(ai.batch_size)
        .with_consent();
    if profile.requires_openai_auth {
        config.api_key = api_key(ai, profile)?.ok_or("err.aiTokenRequired")?;
    } else {
        let file = load_headers(profile)?;
        config = config
            .with_custom_headers(file.pairs())
            .map_err(|_| INVALID)?;
    }
    Ok(config)
}

#[cfg(feature = "remote-ai")]
pub fn request_error(error: &sift_analyze::AdjudicateError, ai: &AiSettings) -> String {
    let text = error.to_string();
    let host = ai
        .active()
        .and_then(|p| tauri::Url::parse(&p.endpoint).ok())
        .and_then(|url| url.host_str().map(str::to_owned))
        .unwrap_or_default();
    if text.contains("[timeout]") {
        "err.aiTimeout".into()
    } else if text.contains("HTTP 404") {
        format!("err.aiNotFound|{host}")
    } else if text.contains("HTTP 401") || text.contains("HTTP 403") {
        if ai.active().is_some_and(|p| !p.requires_openai_auth) {
            "err.aiHeaderAuth".into()
        } else if ai.api_key_from_env().is_some() {
            format!("err.aiAuthEnv|{host}")
        } else {
            format!("err.aiAuthKeychain|{host}")
        }
    } else {
        format!("err.aiRequest|{text}")
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn responses_routes_are_idempotent() {
        for (base, expected) in [
            (
                "https://example.invalid",
                "https://example.invalid/responses",
            ),
            (
                "https://example.invalid/v1/",
                "https://example.invalid/v1/responses",
            ),
            (
                "https://example.invalid/responses/",
                "https://example.invalid/responses",
            ),
            (
                "https://example.invalid/v1/chat/completions",
                "https://example.invalid/v1/responses",
            ),
            (
                "https://example.invalid/base/?version=2",
                "https://example.invalid/base/responses?version=2",
            ),
        ] {
            assert_eq!(endpoint(base, "custom", AiWireApi::Responses), expected);
            assert_eq!(endpoint(expected, "custom", AiWireApi::Responses), expected);
        }
        assert!(validate_endpoint("https://user:dummy@example.invalid", false).is_err());
        assert!(validate_endpoint("http://example.invalid", false).is_err());
        assert!(validate_endpoint("http://127.0.0.1:8080", false).is_ok());
    }
}
