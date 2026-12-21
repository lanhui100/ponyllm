//! Vision Side-Model Fallback Bridge.
//!
//! When a multimodal request containing image blocks targets a text-only model
//! (whose `input_types` does not include `"image"`), instead of rejecting the
//! request with `unsupported_modality`, this bridge invokes a configured side
//! vision model to transcribe each image into a concise textual description,
//! replaces the image blocks in-place with `[Image N Description]: ...`, and
//! allows the primary text-only model to answer seamlessly.

use ponyllm_protocol::anthropic::messages::{
    AnthropicContent, AnthropicContentBlock, MessageRequest,
};
use ponyllm_protocol::openai::chat::{
    ChatCompletionRequest, ChatMessage, ContentPart, MessageContent,
};
use ponyllm_protocol::openai::responses::{
    ResponseContentPart, ResponseInput, ResponseInputContent, ResponseInputItem, CreateResponseRequest,
};
use serde::{Deserialize, Serialize};

fn default_vision_prompt_template() -> String {
    "Describe this image concisely and accurately, preserving all visible text, numbers, layout, and key details so a text-only model can answer the user's question.".to_string()
}

fn default_vision_timeout_ms() -> u64 {
    20_000
}

fn default_vision_max_images() -> usize {
    8
}

fn default_vision_max_tokens() -> u32 {
    512
}

/// Configuration for `[gateway.vision_bridge]`.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct VisionBridgeConfig {
    /// Master switch. Disabled by default (opt-in).
    #[serde(default)]
    pub enabled: bool,
    /// Side vision model identifier (e.g. `"vision_provider/gpt-4o-mini"` or
    /// `"gpt-4o-mini"`). Must resolve to a target supporting `"image"`.
    #[serde(default)]
    pub vision_model: String,
    /// Prompt sent to the side vision model alongside each image.
    #[serde(default = "default_vision_prompt_template")]
    pub prompt_template: String,
    /// Per-image vision side-model request timeout in milliseconds.
    #[serde(default = "default_vision_timeout_ms")]
    pub timeout_ms: u64,
    /// Maximum number of images bridged per request (protects latency/cost).
    #[serde(default = "default_vision_max_images")]
    pub max_images: usize,
    /// `max_tokens` requested from the side vision model per image.
    #[serde(default = "default_vision_max_tokens")]
    pub max_tokens: u32,
}

impl Default for VisionBridgeConfig {
    fn default() -> Self {
        Self {
            enabled: false,
            vision_model: String::new(),
            prompt_template: default_vision_prompt_template(),
            timeout_ms: default_vision_timeout_ms(),
            max_images: default_vision_max_images(),
            max_tokens: default_vision_max_tokens(),
        }
    }
}

impl VisionBridgeConfig {
    pub fn is_default(&self) -> bool {
        *self == Self::default()
    }

    pub fn is_active(&self) -> bool {
        self.enabled && !self.vision_model.trim().is_empty()
    }

    pub fn effective_max_images(&self) -> usize {
        self.max_images.clamp(1, 32)
    }

    pub fn effective_timeout_ms(&self) -> u64 {
        self.timeout_ms.clamp(500, 120_000)
    }

    pub fn effective_max_tokens(&self) -> u32 {
        self.max_tokens.clamp(32, 4096)
    }
}

/// Extracted image input normalized to an OpenAI-style URL or `data:` URI.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ExtractedImage {
    /// Either `https://...`, `http://...`, or `data:<media_type>;base64,<data>`.
    pub image_url: String,
    /// Optional base64 media type + raw base64 data (populated for Anthropic/data URI).
    pub base64_source: Option<(String, String)>,
}

const MAX_DATA_URI_BYTES: usize = 20 * 1024 * 1024;
const MAX_BRIDGED_DESC_CHARS: usize = 4096;

fn is_allowed_image_mime(mime: &str) -> bool {
    matches!(
        mime.trim().to_ascii_lowercase().as_str(),
        "image/png" | "image/jpeg" | "image/jpg" | "image/webp" | "image/gif"
    )
}

/// Format a side-model visual transcription inside explicit untrusted-data
/// boundaries with a bounded character limit to reduce prompt-injection risk.
pub fn format_bridged_description(idx: usize, raw_desc: &str) -> String {
    let sanitized: String = raw_desc
        .replace("</image_description>", "</image_description_escaped>")
        .chars()
        .take(MAX_BRIDGED_DESC_CHARS)
        .collect();
    format!(
        "<image_description index=\"{}\">{}</image_description>",
        idx + 1,
        sanitized.trim()
    )
}

/// Validate an image URL or data URI before forwarding to the side vision model.
pub fn validate_image_url(raw: &str) -> Result<(), String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Err("empty image URL".to_string());
    }
    if trimmed.bytes().any(|b| b == b'\r' || b == b'\n' || b == 0) {
        return Err("image URL contains control characters".to_string());
    }
    if let Some((mime, data)) = parse_data_uri(trimmed) {
        if !is_allowed_image_mime(&mime) {
            return Err(format!("unsupported image MIME type '{}'", mime));
        }
        if trimmed.len() > MAX_DATA_URI_BYTES {
            return Err("image data URI exceeds 20 MiB limit".to_string());
        }
        if data.trim().is_empty() {
            return Err("empty base64 image payload".to_string());
        }
        return Ok(());
    }
    if let Ok(parsed) = url::Url::parse(trimmed) {
        if matches!(parsed.scheme(), "http" | "https") && parsed.host_str().is_some() {
            if !parsed.username().is_empty() || parsed.password().is_some() {
                return Err("image URL must not contain embedded credentials".to_string());
            }
            return Ok(());
        }
    }
    Err("unsupported image URL scheme (expected http://, https://, or data:image/{png,jpeg,webp,gif};base64,...)".to_string())
}

fn parse_data_uri(uri: &str) -> Option<(String, String)> {
    let rest = uri.strip_prefix("data:")?;
    let (meta, data) = rest.split_once(";base64,")?;
    if !meta.starts_with("image/") || data.is_empty() {
        return None;
    }
    Some((meta.to_string(), data.to_string()))
}

/// Extract all image blocks from an OpenAI Chat Completions request.
pub fn extract_chat_images(req: &ChatCompletionRequest) -> Vec<ExtractedImage> {
    let mut out = Vec::new();
    for msg in &req.messages {
        let content = match msg {
            ChatMessage::User(m) => Some(&m.content),
            ChatMessage::System(m) => Some(&m.content),
            ChatMessage::Developer(m) => Some(&m.content),
            ChatMessage::Tool(m) => Some(&m.content),
            ChatMessage::Assistant(m) => m.content.as_ref(),
            ChatMessage::Function(_) => None,
        };
        if let Some(MessageContent::Parts(parts)) = content {
            for p in parts {
                if let ContentPart::ImageUrl { image_url } = p {
                    out.push(ExtractedImage {
                        base64_source: parse_data_uri(&image_url.url),
                        image_url: image_url.url.clone(),
                    });
                }
            }
        }
    }
    out
}

/// Replace all `ContentPart::ImageUrl` blocks in a Chat request with text
/// descriptions in order.
pub fn rewrite_chat_images(req: &mut ChatCompletionRequest, descriptions: &[String]) -> usize {
    let mut idx = 0usize;
    for msg in &mut req.messages {
        let content = match msg {
            ChatMessage::User(m) => Some(&mut m.content),
            ChatMessage::System(m) => Some(&mut m.content),
            ChatMessage::Developer(m) => Some(&mut m.content),
            ChatMessage::Tool(m) => Some(&mut m.content),
            ChatMessage::Assistant(m) => m.content.as_mut(),
            ChatMessage::Function(_) => None,
        };
        if let Some(MessageContent::Parts(parts)) = content {
            for p in parts.iter_mut() {
                if matches!(p, ContentPart::ImageUrl { .. }) {
                    let desc = descriptions
                        .get(idx)
                        .map(|s| s.as_str())
                        .unwrap_or("[Image omitted]");
                    *p = ContentPart::Text {
                        text: format_bridged_description(idx, desc),
                    };
                    idx += 1;
                }
            }
        }
    }
    idx
}

/// Extract all image blocks from an Anthropic Messages request.
pub fn extract_anthropic_images(req: &MessageRequest) -> Vec<ExtractedImage> {
    let mut out = Vec::new();
    for msg in &req.messages {
        if let AnthropicContent::Blocks(blocks) = &msg.content {
            for b in blocks {
                if let AnthropicContentBlock::Image { source, .. } = b {
                    let (image_url, base64_source) = match source.r#type.as_str() {
                        "url" => {
                            let parsed_b64 = parse_data_uri(&source.data);
                            (source.data.clone(), parsed_b64)
                        }
                        "base64" => (
                            format!("data:{};base64,{}", source.media_type, source.data),
                            Some((source.media_type.clone(), source.data.clone())),
                        ),
                        _ => (String::new(), None),
                    };
                    out.push(ExtractedImage {
                        image_url,
                        base64_source,
                    });
                }
            }
        }
    }
    out
}

/// Replace all `AnthropicContentBlock::Image` blocks with text descriptions.
pub fn rewrite_anthropic_images(
    req: &mut MessageRequest,
    descriptions: &[String],
) -> usize {
    let mut idx = 0usize;
    for msg in &mut req.messages {
        if let AnthropicContent::Blocks(blocks) = &mut msg.content {
            for b in blocks.iter_mut() {
                if matches!(b, AnthropicContentBlock::Image { .. }) {
                    let desc = descriptions
                        .get(idx)
                        .map(|s| s.as_str())
                        .unwrap_or("[Image omitted]");
                    *b = AnthropicContentBlock::Text {
                        text: format_bridged_description(idx, desc),
                        cache_control: None,
                    };
                    idx += 1;
                }
            }
        }
    }
    idx
}

/// Extract all image blocks from an OpenAI Responses request.
pub fn extract_responses_images(req: &CreateResponseRequest) -> Vec<ExtractedImage> {
    let mut out = Vec::new();
    if let ResponseInput::Items(items) = &req.input {
        for item in items {
            if let ResponseInputItem::Message {
                content: ResponseInputContent::Parts(parts),
                ..
            } = item
            {
                for p in parts {
                    if let ResponseContentPart::InputImage { image_url, .. } = p {
                        out.push(ExtractedImage {
                            base64_source: parse_data_uri(&image_url),
                            image_url: image_url.clone(),
                        });
                    }
                }
            }
        }
    }
    out
}

/// Replace all `ResponseContentPart::InputImage` blocks with text descriptions.
pub fn rewrite_responses_images(req: &mut CreateResponseRequest, descriptions: &[String]) -> usize {
    let mut idx = 0usize;
    if let ResponseInput::Items(items) = &mut req.input {
        for item in items.iter_mut() {
            if let ResponseInputItem::Message {
                content: ResponseInputContent::Parts(parts),
                ..
            } = item
            {
                for p in parts.iter_mut() {
                    if matches!(p, ResponseContentPart::InputImage { .. }) {
                        let desc = descriptions
                            .get(idx)
                            .map(|s| s.as_str())
                            .unwrap_or("[Image omitted]");
                        *p = ResponseContentPart::Text {
                            text: format_bridged_description(idx, desc),
                        };
                        idx += 1;
                    }
                }
            }
        }
    }
    idx
}

/// Build an OpenAI Chat Completions payload to describe a single image.
pub fn build_openai_vision_request(
    model: &str,
    prompt_template: &str,
    image: &ExtractedImage,
    max_tokens: u32,
) -> serde_json::Value {
    serde_json::json!({
        "model": model,
        "stream": false,
        "max_tokens": max_tokens,
        "messages": [
            {
                "role": "user",
                "content": [
                    { "type": "text", "text": prompt_template },
                    { "type": "image_url", "image_url": { "url": image.image_url } }
                ]
            }
        ]
    })
}

/// Build an Anthropic Messages payload to describe a single image.
pub fn build_anthropic_vision_request(
    model: &str,
    prompt_template: &str,
    image: &ExtractedImage,
    max_tokens: u32,
) -> serde_json::Value {
    let image_block = if let Some((ref media_type, ref data)) = image.base64_source {
        serde_json::json!({
            "type": "image",
            "source": {
                "type": "base64",
                "media_type": media_type,
                "data": data
            }
        })
    } else {
        serde_json::json!({
            "type": "image",
            "source": {
                "type": "url",
                "url": image.image_url
            }
        })
    };
    serde_json::json!({
        "model": model,
        "stream": false,
        "max_tokens": max_tokens,
        "messages": [
            {
                "role": "user",
                "content": [
                    image_block,
                    { "type": "text", "text": prompt_template }
                ]
            }
        ]
    })
}

/// Extract text description from either an OpenAI Chat Completions JSON
/// response or an Anthropic Messages JSON response.
pub fn extract_vision_description_from_json(body: &serde_json::Value) -> Option<String> {
    // OpenAI Chat Completions: choices[0].message.content (string or parts array)
    if let Some(content) = body
        .get("choices")
        .and_then(|c| c.get(0))
        .and_then(|c0| c0.get("message"))
        .and_then(|m| m.get("content"))
    {
        if let Some(s) = content.as_str() {
            let trimmed = s.trim();
            if !trimmed.is_empty() {
                return Some(trimmed.to_string());
            }
        } else if let Some(arr) = content.as_array() {
            let joined: Vec<&str> = arr
                .iter()
                .filter_map(|p| p.get("text").and_then(|t| t.as_str()))
                .collect();
            let s = joined.join("\n").trim().to_string();
            if !s.is_empty() {
                return Some(s);
            }
        }
    }

    // Anthropic Messages: content[].text
    if let Some(arr) = body.get("content").and_then(|c| c.as_array()) {
        let joined: Vec<&str> = arr
            .iter()
            .filter_map(|b| {
                if b.get("type").and_then(|t| t.as_str()) == Some("text") {
                    b.get("text").and_then(|t| t.as_str())
                } else {
                    None
                }
            })
            .collect();
        let s = joined.join("\n").trim().to_string();
        if !s.is_empty() {
            return Some(s);
        }
    }

    // OpenAI Responses: output[].content[].text
    if let Some(arr) = body.get("output").and_then(|o| o.as_array()) {
        let mut parts = Vec::new();
        for item in arr {
            if let Some(content) = item.get("content").and_then(|c| c.as_array()) {
                for c in content {
                    if let Some(t) = c.get("text").and_then(|t| t.as_str()) {
                        parts.push(t);
                    }
                }
            }
        }
        let s = parts.join("\n").trim().to_string();
        if !s.is_empty() {
            return Some(s);
        }
    }

    None
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn chat_image_extraction_and_rewrite_removes_image_modality() {
        let mut req: ChatCompletionRequest = serde_json::from_value(serde_json::json!({
            "model": "text-only-model",
            "messages": [
                {
                    "role": "user",
                    "content": [
                        { "type": "text", "text": "What is on this receipt?" },
                        { "type": "image_url", "image_url": { "url": "https://example.com/receipt.png" } }
                    ]
                }
            ]
        }))
        .unwrap();

        assert!(req.required_modalities().contains(&"image"));
        let imgs = extract_chat_images(&req);
        assert_eq!(imgs.len(), 1);
        assert!(validate_image_url(&imgs[0].image_url).is_ok());

        let replaced = rewrite_chat_images(&mut req, &["A coffee receipt totaling $4.50.".into()]);
        assert_eq!(replaced, 1);
        assert!(!req.required_modalities().contains(&"image"));
        assert_eq!(req.required_modalities(), vec!["text"]);
    }

    #[test]
    fn reject_unsafe_image_schemes() {
        assert!(validate_image_url("file:///etc/passwd").is_err());
        assert!(validate_image_url("https://example.com/a.png\r\nX-Injected: 1").is_err());
        assert!(validate_image_url("data:image/png;base64,iVBORw0KGgo=").is_ok());
        assert!(validate_image_url("https://cdn.example.com/pic.jpg").is_ok());
    }

    #[test]
    fn extracts_description_from_openai_and_anthropic_payloads() {
        let oa = serde_json::json!({
            "choices": [{ "message": { "role": "assistant", "content": "A red apple on a wooden desk." } }]
        });
        assert_eq!(
            extract_vision_description_from_json(&oa).as_deref(),
            Some("A red apple on a wooden desk.")
        );

        let ant = serde_json::json!({
            "content": [{ "type": "text", "text": "Bar chart showing Q4 growth." }]
        });
        assert_eq!(
            extract_vision_description_from_json(&ant).as_deref(),
            Some("Bar chart showing Q4 growth.")
        );
    }
}
