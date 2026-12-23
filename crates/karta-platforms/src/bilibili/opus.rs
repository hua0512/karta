//! Bilibili opus (图文动态) body extraction and [`ParseResult`] construction.
//!
//! The opus endpoint is the only one that preserves the original interleaving
//! of text and images: the dynamic endpoint flattens a post into a summary
//! string plus a flat picture array, which reorders a photo essay into "all
//! text, then all images".

use karta_core::data::{Content, ImageContent, ParseResult};
use karta_core::error::Result;
use karta_core::{Platform, deadline};

use super::BilibiliParser;
use super::api::{ModuleAuthor, OpusDetail, OpusModule, OpusParagraph, OpusTextNode};
use super::dynamic::{DYNAMIC_FEATURES, with_author};
use crate::gallery::limit_images;

/// Ordered text/image body of an opus (图文动态)
const API_OPUS_DETAIL: &str = "https://api.bilibili.com/x/polymer/web-dynamic/v1/opus/detail";

/// Upper bound on the card summary placed in `result.text`.
const MAX_SUMMARY_CHARS: usize = 500;

/// Color Bilibili uses for an image caption, treated as alt text rather than
/// body copy.
const CAPTION_COLOR: &str = "#999999";

impl BilibiliParser {
    /// Parse an `/opus/` link.
    ///
    /// Every opus is also a dynamic with the same id. Risk control often
    /// refuses the opus endpoint to anonymous visitors while still answering
    /// the dynamic one, which has the same content without its order.
    pub(super) async fn fetch_opus_link(&self, opus_id: &str) -> Result<ParseResult> {
        match deadline::stage(2, self.fetch_opus(opus_id)).await {
            Ok(result) => return Ok(result),
            Err(e) => tracing::warn!(
                opus_id,
                error = %e,
                "Opus detail failed; trying the dynamic endpoint"
            ),
        }
        let item = self.fetch_dynamic_item(opus_id).await?;
        let result = self.build_dynamic(&item).await;
        Ok(result.with_url(opus_url(opus_id)))
    }

    /// Parse an opus (图文动态), preserving its text/image order.
    pub(super) async fn fetch_opus(&self, opus_id: &str) -> Result<ParseResult> {
        // `timezone_offset` is UTC+8 in minutes, as the web client sends.
        let params = [
            ("id", opus_id),
            ("timezone_offset", "-480"),
            ("platform", "web"),
            ("features", DYNAMIC_FEATURES),
            ("web_location", "333.1330"),
        ];

        let detail: OpusDetail = self
            .get_wbi_signed(API_OPUS_DETAIL, &params, "Opus data")
            .await?;

        Ok(build_opus_result(&detail, opus_id))
    }
}

fn opus_url(opus_id: &str) -> String {
    format!("https://www.bilibili.com/opus/{opus_id}")
}

/// One element of an opus body, in document order.
#[derive(Debug, Clone, PartialEq, Eq)]
enum OpusNode {
    Text(String),
    Image {
        url: String,
        alt: Option<String>,
        width: Option<u32>,
        height: Option<u32>,
    },
}

/// Build a [`ParseResult`] from an opus detail response.
fn build_opus_result(detail: &OpusDetail, opus_id: &str) -> ParseResult {
    let mut result = ParseResult::new(Platform::Bilibili).with_url(opus_url(opus_id));

    if let Some(title) = detail
        .item
        .basic
        .as_ref()
        .and_then(|basic| basic.title.as_deref())
        .filter(|title| !title.is_empty())
    {
        result = result.with_title(title);
    }

    if let Some(author) = author_module(&detail.item.modules) {
        result = with_author(result, author);
    }

    let mut text_parts = Vec::new();
    for node in extract_nodes(&detail.item.modules) {
        match node {
            OpusNode::Text(text) => {
                text_parts.push(text.clone());
                result.add_content(Content::Text(text));
            }
            OpusNode::Image {
                url,
                alt,
                width,
                height,
            } => {
                let mut image = ImageContent::new().with_url(url);
                if let Some(alt) = alt {
                    image = image.with_alt(alt);
                }
                if let (Some(width), Some(height)) = (width, height) {
                    image = image.with_dimensions(width, height);
                }
                result.add_content(Content::Image(image));
            }
        }
    }

    if !text_parts.is_empty() {
        let summary = truncate_chars(&text_parts.join("\n\n"), MAX_SUMMARY_CHARS);
        result = result.with_text(summary);
    }

    limit_images(&mut result);
    result
}

/// Truncate to `max_chars` characters, appending an ellipsis when cut.
fn truncate_chars(text: &str, max_chars: usize) -> String {
    if text.chars().count() <= max_chars {
        return text.to_owned();
    }
    let truncated: String = text.chars().take(max_chars).collect();
    format!("{}…", truncated.trim_end())
}

fn author_module(modules: &[OpusModule]) -> Option<&ModuleAuthor> {
    modules
        .iter()
        .find(|module| module.module_type == "MODULE_TYPE_AUTHOR")
        .and_then(|module| module.module_author.as_ref())
}

/// Walk the content module's paragraphs, preserving document order.
///
/// A text paragraph right after an image is that image's caption when it has
/// words in [`CAPTION_COLOR`]: those become alt text, anything else stays body
/// copy. Each picture takes at most one caption paragraph; any other
/// paragraph (body text, more pictures) is left for the main walk.
fn extract_nodes(modules: &[OpusModule]) -> Vec<OpusNode> {
    let mut nodes = Vec::new();

    for module in modules {
        if module.module_type != "MODULE_TYPE_CONTENT" {
            continue;
        }
        let Some(content) = &module.module_content else {
            continue;
        };

        let mut paragraphs = content.paragraphs.iter().peekable();
        while let Some(paragraph) = paragraphs.next() {
            if let Some(text) = paragraph_text(paragraph) {
                nodes.push(OpusNode::Text(text));
            }

            let Some(pic) = &paragraph.pic else {
                continue;
            };

            for picture in &pic.pics {
                let (alt, trailing_text) = paragraphs
                    .next_if(|next| is_caption(next))
                    .map(split_caption)
                    .unwrap_or((None, String::new()));

                nodes.push(OpusNode::Image {
                    url: picture.url.clone(),
                    alt,
                    width: picture.width,
                    height: picture.height,
                });

                let trailing_text = trailing_text.trim();
                if !trailing_text.is_empty() {
                    nodes.push(OpusNode::Text(trailing_text.to_string()));
                }
            }
        }
    }

    nodes
}

/// Concatenated body text of a paragraph, or `None` when it carries none.
fn paragraph_text(paragraph: &OpusParagraph) -> Option<String> {
    let nodes = &paragraph
        .text
        .as_ref()
        .or(paragraph.heading.as_ref())?
        .nodes;
    let text: String = text_pieces(nodes)
        .map(|(words, _)| words)
        .collect::<Vec<_>>()
        .concat();

    let text = text.trim();
    (!text.is_empty()).then(|| text.to_string())
}

/// Whether a paragraph is an image caption: no pictures of its own and at
/// least one word in [`CAPTION_COLOR`].
fn is_caption(paragraph: &OpusParagraph) -> bool {
    paragraph.pic.is_none()
        && paragraph.text.as_ref().is_some_and(|text| {
            text_pieces(&text.nodes).any(|(_, color)| color == Some(CAPTION_COLOR))
        })
}

/// Split a caption paragraph into (alt text, remaining body text).
fn split_caption(paragraph: &OpusParagraph) -> (Option<String>, String) {
    let Some(text) = &paragraph.text else {
        return (None, String::new());
    };

    let mut alt = String::new();
    let mut body = String::new();
    for (words, color) in text_pieces(&text.nodes) {
        if color == Some(CAPTION_COLOR) {
            alt.push_str(words);
        } else {
            body.push_str(words);
        }
    }

    let alt = alt.trim();
    ((!alt.is_empty()).then(|| alt.to_string()), body)
}

/// Text/color pairs of the renderable nodes in a text paragraph. Rich nodes
/// have no color of their own and take that of the words before them.
fn text_pieces(nodes: &[OpusTextNode]) -> impl Iterator<Item = (&str, Option<&str>)> {
    let mut color = None;
    nodes
        .iter()
        .filter_map(move |node| match (&node.word, &node.rich) {
            (Some(word), _) => {
                color = word.color.as_deref();
                Some((word.words.as_str(), color))
            }
            (None, Some(rich)) => Some((rich.text.as_str(), color)),
            (None, None) => None,
        })
        .filter(|(text, _)| !text.is_empty())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn detail(json: serde_json::Value) -> OpusDetail {
        serde_json::from_value(json).expect("opus detail should deserialize")
    }

    fn word_node(words: &str, color: Option<&str>) -> serde_json::Value {
        serde_json::json!({
            "type": "TEXT_NODE_TYPE_WORD",
            "word": {"words": words, "color": color},
        })
    }

    /// Node and paragraph shapes as `www.bilibili.com/opus/<id>` embeds them.
    #[test]
    fn headings_and_rich_nodes_are_part_of_the_text() {
        let rich = |kind: &str, text: &str| {
            serde_json::json!({
                "type": "TEXT_NODE_TYPE_RICH",
                "word": null,
                "rich": {"type": kind, "text": text, "orig_text": text, "jump_url": ""},
            })
        };
        let detail = detail(serde_json::json!({
            "item": {
                "modules": [{
                    "module_type": "MODULE_TYPE_CONTENT",
                    "module_content": {"paragraphs": [
                        {"para_type": 8, "text": null, "heading": {
                            "level": 1,
                            "nodes": [word_node("一、键盘", None)]
                        }},
                        {"para_type": 1, "text": {"nodes": [
                            word_node("手感不错", None),
                            rich("RICH_TEXT_NODE_TYPE_EMOJI", "[星星眼]"),
                            word_node("，谢谢", None),
                            rich("RICH_TEXT_NODE_TYPE_AT", "@某人")
                        ]}}
                    ]}
                }]
            }
        }));

        assert_eq!(
            extract_nodes(&detail.item.modules),
            [
                OpusNode::Text("一、键盘".to_string()),
                OpusNode::Text("手感不错[星星眼]，谢谢@某人".to_string()),
            ]
        );
    }

    #[test]
    fn only_caption_paragraphs_are_consumed_by_pictures() {
        let image = |url: &str, alt: Option<&str>| OpusNode::Image {
            url: url.to_string(),
            alt: alt.map(str::to_string),
            width: None,
            height: None,
        };
        let detail = detail(serde_json::json!({
            "item": {
                "modules": [{
                    "module_type": "MODULE_TYPE_CONTENT",
                    "module_content": {"paragraphs": [
                        {"pic": {"pics": [{"url": "https://example.com/1.jpg"}]}},
                        {"pic": {"pics": [{"url": "https://example.com/2.jpg"}]}},
                        {"text": {"nodes": [word_node("第二张的说明", Some(CAPTION_COLOR)), word_node("说明后正文", None)]}},
                        {"pic": {"pics": [
                            {"url": "https://example.com/3.jpg"},
                            {"url": "https://example.com/4.jpg"}
                        ]}},
                        {"text": {"nodes": [word_node("正文", None)]}},
                        {"pic": {"pics": [{"url": "https://example.com/5.jpg"}]}}
                    ]}
                }]
            }
        }));

        let nodes = extract_nodes(&detail.item.modules);

        assert_eq!(
            nodes,
            vec![
                image("https://example.com/1.jpg", None),
                image("https://example.com/2.jpg", Some("第二张的说明")),
                OpusNode::Text("说明后正文".to_string()),
                image("https://example.com/3.jpg", None),
                image("https://example.com/4.jpg", None),
                OpusNode::Text("正文".to_string()),
                image("https://example.com/5.jpg", None),
            ]
        );
    }
}
