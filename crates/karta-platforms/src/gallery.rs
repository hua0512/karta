//! Limit on the images of posts that can have any number of them.

use karta_core::data::{Content, ParseResult};

/// Most images sent for one post. The rest would only swamp the chat.
pub(crate) const MAX_IMAGES: usize = 20;

/// Keep the first [`MAX_IMAGES`] images of a post, and tell how many it has
/// when some were left out. Its text and other media stay as they are.
pub(crate) fn limit_images(result: &mut ParseResult) {
    let total: usize = result
        .contents
        .iter()
        .map(|content| match content {
            Content::Image(_) => 1,
            Content::Graphics(graphics) => graphics.images.len(),
            _ => 0,
        })
        .sum();
    if total <= MAX_IMAGES {
        return;
    }

    let mut room = MAX_IMAGES;
    result.contents.retain_mut(|content| match content {
        Content::Image(_) => {
            let keep = room > 0;
            room = room.saturating_sub(1);
            keep
        }
        Content::Graphics(graphics) => {
            graphics.images.truncate(room);
            room -= graphics.images.len();
            !graphics.images.is_empty()
        }
        _ => true,
    });
    result.add_extra(
        "图片",
        format!("图片过多，仅附前 {MAX_IMAGES} 张（共 {total} 张）"),
    );
}

#[cfg(test)]
mod tests {
    use super::*;
    use karta_core::Platform;
    use karta_core::data::{GraphicsContent, ImageContent, VideoContent};

    fn image() -> Content {
        Content::Image(ImageContent::new())
    }

    fn gallery(count: usize) -> Content {
        Content::Graphics(GraphicsContent::new().with_images(vec![ImageContent::new(); count]))
    }

    /// Contents as a list of image counts, with 0 for anything else.
    fn limited(contents: Vec<Content>) -> (Vec<usize>, Option<String>) {
        let mut result = ParseResult::new(Platform::Nga).with_contents(contents);
        limit_images(&mut result);
        let counts = result
            .contents
            .iter()
            .map(|content| match content {
                Content::Image(_) => 1,
                Content::Graphics(graphics) => graphics.images.len(),
                _ => 0,
            })
            .collect();
        (counts, result.extra.get("图片").cloned())
    }

    #[test]
    fn only_images_past_the_limit_are_left_out() {
        assert_eq!(limited(vec![gallery(20)]), (vec![20], None));
        assert_eq!(
            limited(vec![gallery(21)]),
            (
                vec![20],
                Some("图片过多，仅附前 20 张（共 21 张）".to_string())
            )
        );

        // Images and galleries share the limit; everything else is kept.
        assert_eq!(
            limited(vec![
                image(),
                Content::Text("one".to_string()),
                gallery(18),
                gallery(5),
                Content::Text("two".to_string()),
                image(),
                gallery(3),
                Content::Video(VideoContent::new()),
            ]),
            (
                vec![1, 0, 18, 1, 0, 0],
                Some("图片过多，仅附前 20 张（共 28 张）".to_string())
            )
        );
    }
}
