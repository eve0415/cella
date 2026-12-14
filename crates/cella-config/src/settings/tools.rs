use serde::Deserialize;

use super::{Antigravity, ClaudeCode, Codex, Gemini, GeminiApi, Nvim, Tmux};

#[derive(Debug, Clone, Deserialize, Default)]
#[serde(deny_unknown_fields)]
pub struct Tools {
    /// Tools to eagerly install during `cella up`.
    ///
    /// Valid values: `"antigravity"`, `"claude-code"`, `"codex"`, `"gemini"`, `"gemini-api"`, `"nvim"`, `"tmux"`.
    #[serde(default)]
    pub install: Vec<String>,

    #[serde(default)]
    pub antigravity: Antigravity,

    #[serde(default, rename = "claude-code")]
    pub claude_code: ClaudeCode,

    #[serde(default)]
    pub codex: Codex,

    #[serde(default)]
    pub gemini: Gemini,

    #[serde(default, rename = "gemini-api")]
    pub gemini_api: GeminiApi,

    #[serde(default)]
    pub nvim: Nvim,

    #[serde(default)]
    pub tmux: Tmux,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn kebab_case_claude_code_key() {
        let toml_str = r#"
[claude-code]
version = "1.0.58"
"#;
        let tools: Tools = toml::from_str(toml_str).unwrap();
        assert_eq!(tools.claude_code.version, "1.0.58");
        assert!(tools.codex.forward_config);
    }

    #[test]
    fn partial_tools_config() {
        let toml_str = r#"
[codex]
forward_config = false
version = "0.1.2"
"#;
        let tools: Tools = toml::from_str(toml_str).unwrap();
        assert!(!tools.codex.forward_config);
        assert_eq!(tools.codex.version, "0.1.2");
        assert!(tools.claude_code.forward_config);
        assert!(tools.gemini.forward_config);
    }

    #[test]
    fn unknown_tool_rejected() {
        let result = toml::from_str::<Tools>("[unknown_tool]\nforward_config = true\n");
        assert!(result.is_err());
    }

    #[test]
    fn antigravity_accepts_an_empty_table() {
        let tools: Tools = toml::from_str("[antigravity]").unwrap();
        let Antigravity {} = tools.antigravity;
    }

    #[test]
    fn antigravity_rejects_unknown_fields() {
        for field in [r#"version = "1""#, "forward_config = false"] {
            assert!(toml::from_str::<Tools>(&format!("[antigravity]\n{field}")).is_err());
        }
    }

    #[test]
    fn gemini_api_version_defaults_to_latest() {
        for input in ["", "[gemini-api]"] {
            let tools: Tools = toml::from_str(input).unwrap();
            assert_eq!(tools.gemini_api.version, "latest");
        }
    }

    #[test]
    fn gemini_api_accepts_a_version_pin() {
        let tools: Tools = toml::from_str("[gemini-api]\nversion = \"0.7.0\"").unwrap();
        assert_eq!(tools.gemini_api.version, "0.7.0");
    }

    #[test]
    fn gemini_api_rejects_unknown_fields() {
        assert!(toml::from_str::<Tools>("[gemini-api]\nforward_config = true").is_err());
    }

    #[test]
    fn install_list_accepts_antigravity_and_gemini_api() {
        let tools: Tools = toml::from_str(r#"install = ["antigravity", "gemini-api"]"#).unwrap();
        assert_eq!(tools.install, ["antigravity", "gemini-api"]);
    }

    #[test]
    fn install_list_defaults_empty() {
        let tools: Tools = toml::from_str("").unwrap();
        assert!(tools.install.is_empty());
    }

    #[test]
    fn install_list_parses() {
        let tools: Tools = toml::from_str(r#"install = ["claude-code", "nvim", "tmux"]"#).unwrap();
        assert_eq!(tools.install, vec!["claude-code", "nvim", "tmux"]);
    }

    #[test]
    fn install_list_with_tool_config() {
        let toml_str = r#"
install = ["claude-code"]

[claude-code]
version = "1.0.58"
"#;
        let tools: Tools = toml::from_str(toml_str).unwrap();
        assert_eq!(tools.install, vec!["claude-code"]);
        assert_eq!(tools.claude_code.version, "1.0.58");
    }
}
