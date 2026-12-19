//! A content block with any inline file data replaced by a short text, inside tool results
//! too. A sub-agent's saved conversation is mostly screenshots (up to 122 MB), and its
//! detail asks for it every few seconds while the agent runs.
use base64::Engine;
use base64::engine::general_purpose::STANDARD_NO_PAD;
use serde_json::{Map, Value, json};

/// PNG states its size in its first 24 bytes and JPEG after its tables, which these
/// characters (48 KiB decoded) cover for screenshots; a larger header leaves it unknown.
const IMAGE_HEAD_CHARS: usize = 64 * 1024;

fn be32(bytes: &[u8], at: usize) -> u32 {
    u32::from_be_bytes([bytes[at], bytes[at + 1], bytes[at + 2], bytes[at + 3]])
}

fn be16(bytes: &[u8], at: usize) -> u32 {
    u32::from(u16::from_be_bytes([bytes[at], bytes[at + 1]]))
}

fn png_size(bytes: &[u8]) -> Option<(u32, u32)> {
    if bytes.len() < 24 || be32(bytes, 0) != 0x8950_4e47 || &bytes[12..16] != b"IHDR" {
        return None;
    }
    Some((be32(bytes, 16), be32(bytes, 20)))
}

fn jpeg_size(bytes: &[u8]) -> Option<(u32, u32)> {
    if bytes.len() < 4 || bytes[0] != 0xff || bytes[1] != 0xd8 {
        return None;
    }
    let mut at = 2;
    while at + 9 <= bytes.len() {
        if bytes[at] != 0xff {
            return None;
        }
        let marker = bytes[at + 1];
        // Fill bytes may pad a marker.
        if marker == 0xff {
            at += 1;
            continue;
        }
        // Start-of-frame markers; C4, C8 and CC share the range but hold tables.
        if (0xc0..=0xcf).contains(&marker) && ![0xc4, 0xc8, 0xcc].contains(&marker) {
            return Some((be16(bytes, at + 7), be16(bytes, at + 5)));
        }
        at += 2 + be16(bytes, at + 2) as usize;
    }
    None
}

fn image_size(data: &str) -> Option<(u32, u32)> {
    let mut end = data.len().min(IMAGE_HEAD_CHARS);
    while !data.is_char_boundary(end) {
        end -= 1;
    }
    let head = data[..end].trim_end_matches('=');
    // A single dangling character cannot be decoded; Node's decoder drops it.
    let head = &head[..head.len() - usize::from(head.len() % 4 == 1)];
    let bytes = STANDARD_NO_PAD.decode(head).ok()?;
    png_size(&bytes).or_else(|| jpeg_size(&bytes)).filter(|(w, h)| *w > 0 && *h > 0)
}

/// `part` with inline base64 data swapped for a short text, recursively through `content`.
pub fn without_inline_data(part: &Value) -> Value {
    let Some(block) = part.as_object() else {
        return part.clone();
    };
    if let Some(source) = block.get("source").and_then(Value::as_object)
        && source.get("type").and_then(Value::as_str) == Some("base64")
        && let Some(data) = source.get("data").and_then(Value::as_str)
    {
        let media_type = source.get("media_type").and_then(Value::as_str);
        let is_image = block.get("type").and_then(Value::as_str) == Some("image")
            || media_type.is_some_and(|m| m.starts_with("image/"));
        if !is_image {
            return json!({"type": "text", "text": "[Attached file]"});
        }
        let text = match image_size(data) {
            Some((w, h)) => format!("[Screenshot {w}×{h}]"),
            None => "[Screenshot]".to_string(),
        };
        return json!({"type": "text", "text": text});
    }
    match block.get("content") {
        Some(Value::Array(content)) => {
            let mut out: Map<String, Value> = block.clone();
            out.insert("content".into(), Value::Array(content.iter().map(without_inline_data).collect()));
            Value::Object(out)
        }
        _ => part.clone(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn png(width: u32, height: u32) -> String {
        let mut bytes = vec![0x89, b'P', b'N', b'G', 0x0d, 0x0a, 0x1a, 0x0a, 0, 0, 0, 13];
        bytes.extend(b"IHDR");
        bytes.extend(width.to_be_bytes());
        bytes.extend(height.to_be_bytes());
        base64::engine::general_purpose::STANDARD.encode(bytes)
    }

    #[test]
    fn names_a_screenshot_by_its_size_and_other_files_by_kind() {
        let image = json!({"type":"image","source":{"type":"base64","media_type":"image/png","data":png(1280, 720)}});
        assert_eq!(without_inline_data(&image), json!({"type":"text","text":"[Screenshot 1280×720]"}));
        let unknown = json!({"type":"image","source":{"type":"base64","media_type":"image/png","data":"AAAA"}});
        assert_eq!(without_inline_data(&unknown), json!({"type":"text","text":"[Screenshot]"}));
        let file = json!({"type":"document","source":{"type":"base64","media_type":"application/pdf","data":"AAAA"}});
        assert_eq!(without_inline_data(&file), json!({"type":"text","text":"[Attached file]"}));
    }

    #[test]
    fn reaches_into_tool_results() {
        let result = json!({"type":"tool_result","tool_use_id":"t","content":[
            {"type":"text","text":"ok"},
            {"type":"image","source":{"type":"base64","media_type":"image/png","data":png(2, 3)}}]});
        let out = without_inline_data(&result);
        assert_eq!(out["content"][0]["text"], "ok");
        assert_eq!(out["content"][1]["text"], "[Screenshot 2×3]");
        assert_eq!(out["tool_use_id"], "t");
    }
}
