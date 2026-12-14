use serde::Deserialize;

/// Antigravity CLI tool settings.
#[derive(Debug, Clone, Deserialize, Default)]
#[serde(deny_unknown_fields, try_from = "toml::Table")]
pub struct Antigravity {}

// Serde's derive for an empty braced struct generates an empty field enum, which `clippy::empty_enums` rejects, so deserialize through `try_from` instead.
impl TryFrom<toml::Table> for Antigravity {
    type Error = String;

    fn try_from(fields: toml::Table) -> Result<Self, Self::Error> {
        if let Some(field) = fields.keys().next() {
            return Err(format!("unknown field `{field}`, expected an empty table"));
        }
        Ok(Self {})
    }
}
