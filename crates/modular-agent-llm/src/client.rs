//! Share the connection pool, but keep credentials and timeouts per request.

use std::sync::LazyLock;
use std::time::Duration;

use modular_agent_core::{Error, Result};
use reqwest::{Client, Url, redirect::Policy};
use serde_json::Value;

static CLIENT: LazyLock<Result<Client>> = LazyLock::new(|| {
    Client::builder()
        .redirect(Policy::none())
        .build()
        .map_err(|_| Error::IoError("Cannot initialize the LLM HTTP client".into()))
});

// Do not include URLs, request headers, or server-provided error bodies in errors.
fn request_error(error: reqwest::Error) -> Error {
    if error.is_timeout() {
        Error::Timeout("LLM request".into())
    } else if error.is_builder() {
        Error::InvalidConfig("Invalid LLM request settings".into())
    } else if error.is_decode() {
        Error::JsonParseError("Invalid JSON in LLM response".into())
    } else if error.is_connect() {
        Error::IoError("Could not connect to LLM provider".into())
    } else {
        Error::IoError("LLM request failed".into())
    }
}

pub(crate) async fn post(
    base_url: &str,
    path: &str,
    key: Option<&str>,
    body: &Value,
    timeout: Duration,
) -> Result<Value> {
    let mut url = Url::parse(base_url)
        .ok()
        .filter(|url| {
            matches!(url.scheme(), "http" | "https")
                && url.username().is_empty()
                && url.password().is_none()
        })
        .ok_or_else(|| {
            Error::InvalidConfig("Expected an HTTP(S) baseUrl without credentials".into())
        })?;
    url.path_segments_mut()
        .expect("HTTP URL")
        .pop_if_empty()
        .extend(path.split('/'));

    let client = CLIENT.as_ref().map_err(Clone::clone)?;
    let mut request = client.post(url).timeout(timeout).json(body);
    if let Some(key) = key {
        request = request.bearer_auth(key);
    }
    let response = request.send().await.map_err(request_error)?;
    if !response.status().is_success() {
        return Err(Error::IoError(format!(
            "LLM provider returned HTTP {}",
            response.status()
        )));
    }
    response.json().await.map_err(request_error)
}
