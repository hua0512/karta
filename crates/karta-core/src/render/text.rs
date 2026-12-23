use std::collections::HashMap;

use async_trait::async_trait;

use crate::data::ParseResult;
use crate::download::SharedDownloader;
use crate::error::RenderResult;
use crate::message::RenderOutput;

use super::hydrate::{HydrateFor, hydrate};
use super::media::{Collected, Item, body_text, collect_contents};
use super::video::CoverFallback;
use super::{PendingMedia, RenderOptions, Rendered, Renderer};

/// Text-based renderer
pub struct TextRenderer {
    options: RenderOptions,
}

impl TextRenderer {
    pub fn new(options: RenderOptions) -> Self {
        Self { options }
    }

    /// Format the header line
    fn format_header(&self, result: &ParseResult) -> String {
        let mut parts = vec![format!("[{}]", result.platform)];

        if let Some(author) = &result.author {
            parts.push(format!("@{}", author.name));
        }

        if let Some(title) = &result.title {
            parts.push(format!("| {}", title));
        }

        parts.join(" ")
    }

    /// Format extra info (including structured tags and legacy `标签`/`tags` entries)
    fn format_extra(&self, result: &ParseResult) -> Option<String> {
        if result.tags.is_empty() && result.extra.is_empty() {
            return None;
        }

        let mut tags: Vec<String> = Vec::new();
        for tag in &result.tags {
            let cleaned = crate::data::tags::normalize_tag_name(tag);
            if !cleaned.is_empty() && !tags.iter().any(|existing| existing == cleaned) {
                tags.push(cleaned.to_owned());
            }
        }

        let mut fields: Vec<_> = result.extra.iter().collect();
        fields.sort_by_key(|(k, _)| *k);

        let mut parts: Vec<String> = Vec::new();
        for (k, v) in fields {
            if matches!(k.as_str(), "标签" | "tags") {
                for parsed in crate::data::tags::parse_tag_list(v) {
                    if !tags.iter().any(|existing| existing == &parsed) {
                        tags.push(parsed);
                    }
                }
                continue;
            }
            if let Some(formatted) = super::extra::format_extra_entry(k, v, ": ") {
                parts.push(formatted);
            }
        }

        if !tags.is_empty() {
            let formatted_tags = tags
                .iter()
                .map(|tag| format!("#{tag}"))
                .collect::<Vec<_>>()
                .join(" ");
            parts.push(format!("标签: {formatted_tags}"));
        }

        (!parts.is_empty()).then(|| parts.join(" | "))
    }

    /// Header, extra info and link of a single result (without repost)
    fn render_single(&self, result: &ParseResult) -> String {
        let mut lines = vec![self.format_header(result)];
        lines.extend(self.format_extra(result));
        if self.options.append_url
            && let Some(url) = &result.url
        {
            lines.push(format!("链接: {url}"));
        }
        lines.join("\n")
    }

    /// Whether text and images go out as one bundle.
    fn should_bundle(&self, collected: &Collected) -> bool {
        // Character counts (see `split_text_segments`), not byte lengths,
        // which would trip the threshold about 3x early for CJK.
        let mut text_chars = 0;
        let mut media = collected.pending.len();
        for item in &collected.items {
            match item {
                Item::Text(text) => text_chars += text.chars().count(),
                Item::Image(_) => media += 1,
            }
        }
        let options = &self.options;
        options.forward_contents
            || (options.forward_text_threshold > 0 && text_chars > options.forward_text_threshold)
            || (options.forward_media_threshold > 0 && media > options.forward_media_threshold)
    }
}

impl Default for TextRenderer {
    fn default() -> Self {
        // RenderOptions::default() derives from Config::default(), so renderer
        // defaults track the config serde defaults.
        Self::new(RenderOptions::default())
    }
}

#[async_trait]
impl Renderer for TextRenderer {
    async fn render(
        &self,
        result: &ParseResult,
        downloader: &SharedDownloader,
    ) -> RenderResult<Rendered> {
        tracing::debug!(
            platform = %result.platform,
            contents = result.contents.len(),
            "TextRenderer: rendering"
        );

        let hydrated = hydrate(result.clone(), downloader, &self.options, HydrateFor::Text).await;

        // The post, then whatever it reposts, each followed by its contents.
        let mut collected = Collected::default();
        let mut current = Some(&hydrated.result);
        let mut header = self.render_single(&hydrated.result);
        while let Some(post) = current {
            collected.push_text(&header);
            collected.push_text(body_text(post).unwrap_or_default());
            collect_contents(
                &mut collected,
                post,
                downloader,
                &self.options,
                CoverFallback::Send,
                HashMap::new(),
            );
            current = post.repost.as_deref();
            if let Some(repost) = current {
                header = format!("转发自:\n{}", self.render_single(repost));
            }
        }

        let bundle = self.should_bundle(&collected);
        let notice = collected.failure_notice();
        let messages: Vec<_> = collected
            .items
            .into_iter()
            .map(Item::into_message)
            .collect();
        // A bundle of one message is pointless; send it plainly.
        let mut ready = if bundle && messages.len() > 1 {
            vec![RenderOutput::Bundle(messages)]
        } else {
            messages.into_iter().map(RenderOutput::Message).collect()
        };
        ready.extend(notice);
        if self.options.use_base64 {
            super::encode_base64(&mut ready).await;
        }

        Ok(Rendered {
            ready,
            pending: PendingMedia::new(collected.pending, &self.options),
        })
    }
}
