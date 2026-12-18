use serde::{Deserialize, Deserializer, Serialize, Serializer};
use std::fmt;
use std::str::FromStr;

/// Native upstream wire protocol of a provider or model.
///
/// Inbound protocol is fixed by the HTTP path (`/v1/chat/completions`,
/// `/v1/responses`, `/v1/messages`); outbound protocol is resolved as
/// model override > provider default > legacy URL heuristic.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum UpstreamProtocol {
    /// OpenAI Chat Completions (`/v1/chat/completions`)
    #[default]
    Chat,
    /// OpenAI Responses (`/v1/responses`)
    Responses,
    /// Anthropic Messages (`/v1/messages`)
    Anthropic,
    /// Google Gemini API (Generative Language, native `generateContent`)
    Gemini,
    /// Google Antigravity Internal API
    Antigravity,
    /// Systemone透传 (zen-jev `/systemone` 纯透传,body原样转发)
    Systemone,
}

impl UpstreamProtocol {
    pub fn as_str(&self) -> &'static str {
        match self {
            Self::Chat => "chat",
            Self::Responses => "responses",
            Self::Anthropic => "anthropic",
            Self::Gemini => "gemini",
            Self::Antigravity => "antigravity",
            Self::Systemone => "systemone",
        }
    }

    pub fn is_systemone(&self) -> bool {
        matches!(self, Self::Systemone)
    }

    pub fn is_anthropic(&self) -> bool {
        matches!(self, Self::Anthropic)
    }

    pub fn is_antigravity(&self) -> bool {
        matches!(self, Self::Antigravity)
    }

    pub fn is_gemini(&self) -> bool {
        matches!(self, Self::Gemini)
    }
}

impl FromStr for UpstreamProtocol {
    type Err = String;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        match s.trim().to_ascii_lowercase().as_str() {
            "chat" | "chat.completions" | "chat_completions" | "openai-chat" | "openai" => {
                Ok(Self::Chat)
            }
            "responses" | "response" | "openai-responses" | "openai_responses" => {
                Ok(Self::Responses)
            }
            "anthropic" | "messages" | "claude" => Ok(Self::Anthropic),
            "gemini" | "google" | "google-gemini" | "google_gemini" | "generativelanguage"
            | "aistudio" => Ok(Self::Gemini),
            "antigravity" | "ant" | "gcli" | "cloudcode" => Ok(Self::Antigravity),
            "systemone" | "system_one" | "system-one" => Ok(Self::Systemone),
            _ => Err(format!("Unknown upstream protocol '{}'", s)),
        }
    }
}

impl fmt::Display for UpstreamProtocol {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}", self.as_str())
    }
}

impl Serialize for UpstreamProtocol {
    fn serialize<S>(&self, serializer: S) -> Result<S::Ok, S::Error>
    where
        S: Serializer,
    {
        serializer.serialize_str(self.as_str())
    }
}

impl<'de> Deserialize<'de> for UpstreamProtocol {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: Deserializer<'de>,
    {
        let s = String::deserialize(deserializer)?;
        Self::from_str(&s).map_err(serde::de::Error::custom)
    }
}

/// Extensible protocol reference that keeps [`UpstreamProtocol`] `Copy` while
/// allowing built-in or external plugins to declare custom wire protocols
/// (e.g. `"plugin:bedrock"`, `"plugin:codex-cli"`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PluginProtocolRef {
    Builtin(UpstreamProtocol),
    Plugin(String),
}

impl PluginProtocolRef {
    pub fn parse(raw: &str) -> Self {
        let trimmed = raw.trim();
        if let Ok(builtin) = UpstreamProtocol::from_str(trimmed) {
            Self::Builtin(builtin)
        } else {
            Self::Plugin(trimmed.to_ascii_lowercase())
        }
    }

    pub fn as_str(&self) -> &str {
        match self {
            Self::Builtin(p) => p.as_str(),
            Self::Plugin(name) => name.as_str(),
        }
    }
}
