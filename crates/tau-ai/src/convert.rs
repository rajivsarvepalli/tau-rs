//! Helpers adapters share when they translate Tau messages into a vendor's wire format.

use std::borrow::Cow;

use sha2::{Digest, Sha256};

use crate::message::{ContentBlock, ImageContent, UserContent};

/// Text sent instead of a user image when the model cannot see images.
pub const NON_VISION_USER_IMAGE_PLACEHOLDER: &str =
    "(image omitted: current model does not support image input; image contents are unavailable, do not infer or describe them)";

/// Text sent instead of a tool-result image when the model cannot see images.
pub const NON_VISION_TOOL_IMAGE_PLACEHOLDER: &str = "(tool image omitted: current model does not support image input; image contents are unavailable, do not infer or describe them; ask the user to switch to a vision-capable model)";

/// Visible text and sendable images of a block list. Without image support, images become one
/// explicit placeholder line so the model knows something was left out.
pub fn text_and_images<'a>(blocks: &'a [ContentBlock], supports_images: bool, placeholder: &str) -> (String, Vec<&'a ImageContent>) {
    let mut text = String::new();
    let mut images = Vec::new();
    for block in blocks {
        match block {
            ContentBlock::Text(block) => text.push_str(&block.text),
            ContentBlock::Image(image) => images.push(image),
        }
    }
    if !supports_images && !images.is_empty() {
        if !text.is_empty() {
            text.push('\n');
        }
        text.push_str(placeholder);
        images.clear();
    }
    (text, images)
}

/// [`text_and_images`] for user content, which may be a plain string.
pub fn user_text_and_images(content: &UserContent, supports_images: bool) -> (String, Vec<&ImageContent>) {
    match content {
        UserContent::Text(text) => (text.clone(), Vec::new()),
        UserContent::Blocks(blocks) => text_and_images(blocks, supports_images, NON_VISION_USER_IMAGE_PLACEHOLDER),
    }
}

/// A `data:` URL for an image.
pub fn image_data_url(image: &ImageContent) -> String {
    format!("data:{};base64,{}", image.mime_type, image.data)
}

/// A tool-call id every supported provider accepts.
///
/// Ids that already use only `[A-Za-z0-9_-]` and are at most 64 characters pass unchanged, so
/// same-provider replay keeps native ids. Others (for example Codex's `call|item` pairs) become
/// `tc_` plus 40 hex digits of their SHA-256: deterministic, so a call and its result convert to
/// the same id independently, and distinct ids never collapse together.
pub fn portable_tool_call_id(value: &str) -> Cow<'_, str> {
    let portable = !value.is_empty() && value.len() <= 64 && value.bytes().all(|byte| byte.is_ascii_alphanumeric() || byte == b'_' || byte == b'-');
    if portable {
        return Cow::Borrowed(value);
    }
    let digest = Sha256::digest(value.as_bytes());
    Cow::Owned(format!("tc_{}", &hex(&digest)[..40]))
}

/// Lowercase hexadecimal encoding.
pub fn hex(bytes: &[u8]) -> String {
    const DIGITS: &[u8; 16] = b"0123456789abcdef";
    let mut out = String::with_capacity(bytes.len() * 2);
    for byte in bytes {
        out.push(DIGITS[(byte >> 4) as usize] as char);
        out.push(DIGITS[(byte & 0x0f) as usize] as char);
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn images_become_a_placeholder_without_vision() {
        let blocks = vec![ContentBlock::text("look"), ContentBlock::image("AA", "image/png")];
        let (text, images) = text_and_images(&blocks, false, "(no image)");
        assert_eq!(text, "look\n(no image)");
        assert!(images.is_empty());
        let (text, images) = text_and_images(&blocks, true, "(no image)");
        assert_eq!(text, "look");
        assert_eq!(images.len(), 1);
        assert_eq!(image_data_url(images[0]), "data:image/png;base64,AA");
    }

    #[test]
    fn tool_call_ids_are_kept_or_hashed_deterministically() {
        assert_eq!(portable_tool_call_id("toolu_01ABC-x"), "toolu_01ABC-x");
        let codex = portable_tool_call_id("call_X|fc_0ca1");
        assert!(codex.starts_with("tc_") && codex.len() == 43);
        assert_eq!(codex, portable_tool_call_id("call_X|fc_0ca1"));
        assert_ne!(portable_tool_call_id("a|b"), portable_tool_call_id("a_b"));
        assert!(portable_tool_call_id("").starts_with("tc_"));
        assert!(portable_tool_call_id(&"x".repeat(65)).starts_with("tc_"));
    }
}
