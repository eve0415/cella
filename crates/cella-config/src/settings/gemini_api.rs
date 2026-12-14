use serde::Deserialize;

fn default_latest() -> String {
    "latest".to_string()
}

/// Gemini API CLI tool settings.
#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct GeminiApi {
    /// Version to install, either `"latest"` or a release tag such as `"v0.7.0"`.
    #[serde(default = "default_latest")]
    pub version: String,
}

impl Default for GeminiApi {
    fn default() -> Self {
        Self {
            version: default_latest(),
        }
    }
}
