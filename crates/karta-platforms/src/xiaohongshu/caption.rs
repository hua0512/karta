//! Xiaohongshu-specific topic markup decoding.
//!
//! Xiaohongshu embeds proprietary bracketed markers such as `#海缸[话题]#` and
//! `#上海[地点]#` inside note descriptions. This module only decodes that
//! platform markup into standard `#<name>` tokens and returns the decoded names
//! as matching hints; all tag stripping, deduplication, and rendering live in
//! `karta_core::data::tags`.

use std::borrow::Cow;

/// Decode Xiaohongshu `#<name>[<kind>]#` tokens into standard `#<name>` tokens.
///
/// Returns `(decoded_text, decoded_tag_names)` without allocating when `desc`
/// contains no `]#` markup. When decoded markup is immediately followed by
/// unspaced prose (e.g. `#成都[话题]#真好玩`), a single space is inserted so
/// downstream generic hashtag parsing does not fuse the prose onto the tag.
pub(super) fn decode_topic_markup<'a>(
    desc: &'a str,
    known_tags: &[String],
) -> (Cow<'a, str>, Vec<String>) {
    if !desc.contains("]#") {
        return (Cow::Borrowed(desc), Vec::new());
    }

    let mut sorted_known: Vec<&str> = known_tags.iter().map(String::as_str).collect();
    sorted_known.sort_unstable_by_key(|tag| std::cmp::Reverse(tag.len()));

    let mut out = String::new();
    let mut decoded_names = Vec::new();
    let mut copied = 0;
    let mut pos = 0;

    while pos < desc.len() {
        if desc.as_bytes()[pos] == b'#'
            && let Some((end, name)) = parse_markup_at(desc, pos, &sorted_known)
        {
            if out.is_empty() {
                out.reserve(desc.len());
            }
            out.push_str(&desc[copied..pos]);
            out.push('#');
            out.push_str(name);
            if desc[end..]
                .chars()
                .next()
                .is_some_and(|next| !is_markup_following_boundary(next))
            {
                out.push(' ');
            }
            if !decoded_names.iter().any(|existing| existing == name) {
                decoded_names.push(name.to_owned());
            }
            copied = end;
            pos = end;
            continue;
        }
        let ch = desc[pos..].chars().next().expect("pos < desc.len()");
        pos += ch.len_utf8();
    }

    if copied == 0 {
        return (Cow::Borrowed(desc), decoded_names);
    }

    out.push_str(&desc[copied..]);
    (Cow::Owned(out), decoded_names)
}

fn parse_markup_at<'a>(
    text: &'a str,
    pos: usize,
    sorted_known: &[&str],
) -> Option<(usize, &'a str)> {
    let rest = text.get(pos..)?.strip_prefix('#')?;
    if rest.is_empty() {
        return None;
    }

    // 1. Known `tagList` entry followed by a valid Xiaohongshu `[<kind>]#`
    // marker (checked first so tag names containing `#`, e.g. `#C#[话题]#`,
    // decode cleanly without swallowing `[笑哭R]` emoji before the next `#tag`).
    for &tag in sorted_known {
        if let Some(after) = rest.strip_prefix(tag)
            && let Some(kind_rest) = after.strip_prefix('[')
            && let Some(close) = kind_rest.find(']')
            && kind_rest.as_bytes().get(close + 1) == Some(&b'#')
        {
            let kind = &kind_rest[..close];
            if is_known_xhs_tag_kind(kind) {
                let end = pos + 1 + tag.len() + 1 + close + 2;
                return Some((end, &rest[..tag.len()]));
            }
        }
    }

    // 2. General `#<name>[<kind>]#` for known Xiaohongshu tag kinds, bounded to
    // the next `#` or newline so scanning stays strictly linear `O(N)`.
    let stop_idx = rest.find(['#', '\r', '\n'])?;
    if rest.as_bytes()[stop_idx] != b'#' {
        return None;
    }
    let inner = &rest[..stop_idx];
    let without_close = inner.strip_suffix(']')?;
    let open = without_close.rfind('[')?;
    let name = without_close[..open].trim();
    let kind = &without_close[open + 1..];
    if !name.is_empty() && is_known_xhs_tag_kind(kind) {
        let end = pos + 1 + stop_idx + 1;
        return Some((end, name));
    }

    None
}

/// Characters that already delimit a decoded `#<name>` token from what follows,
/// so no separating space needs to be inserted after stripping `[话题]#`.
fn is_markup_following_boundary(ch: char) -> bool {
    ch.is_whitespace()
        || matches!(
            ch,
            '#' | ','
                | '，'
                | '。'
                | '、'
                | ';'
                | '；'
                | ':'
                | '：'
                | '!'
                | '！'
                | '?'
                | '？'
                | '('
                | ')'
                | '（'
                | '）'
                | '['
                | ']'
                | '【'
                | '】'
                | '{'
                | '}'
                | '<'
                | '>'
                | '《'
                | '》'
                | '"'
                | '\''
                | '“'
                | '”'
                | '‘'
                | '’'
        )
}

fn is_known_xhs_tag_kind(kind: &str) -> bool {
    matches!(
        kind,
        "话题"
            | "自定义话题"
            | "topic"
            | "地点"
            | "商品"
            | "影视综"
            | "品牌"
            | "活动"
            | "图书"
            | "音乐"
            | "游戏"
            | "人物"
            | "投票"
            | "PK"
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    fn tags(items: &[&str]) -> Vec<String> {
        items.iter().map(|&s| s.to_owned()).collect()
    }

    #[test]
    fn decodes_xhs_topic_markup_without_allocating_on_plain_text() {
        let (decoded, names) = decode_topic_markup("凌晨四点爬山拍到的日出", &[]);
        assert!(matches!(decoded, Cow::Borrowed("凌晨四点爬山拍到的日出")));
        assert!(names.is_empty());

        let (decoded, names) = decode_topic_markup(
            "今天去 #成都[话题]# 吃火锅，超赞[笑哭R]\n#上海[地点]# #C#[话题]#",
            &tags(&["C#"]),
        );
        assert_eq!(decoded, "今天去 #成都 吃火锅，超赞[笑哭R]\n#上海 #C#");
        assert_eq!(names, tags(&["成都", "上海", "C#"]));
    }

    #[test]
    fn inserts_space_before_unspaced_prose_but_keeps_adjacent_tags_and_emojis() {
        let (decoded, _) = decode_topic_markup("#成都[话题]#真好玩", &tags(&["成都"]));
        assert_eq!(decoded, "#成都 真好玩");

        let (decoded, _) = decode_topic_markup("今天去#成都[话题]#吃火锅", &tags(&["成都"]));
        assert_eq!(decoded, "今天去#成都 吃火锅");

        let (decoded, _) = decode_topic_markup("#成都[话题]#，吃火锅", &tags(&["成都"]));
        assert_eq!(decoded, "#成都，吃火锅");

        let (decoded, _) =
            decode_topic_markup("#海缸[话题]##海参[话题]#", &tags(&["海缸", "海参"]));
        assert_eq!(decoded, "#海缸#海参");

        // Inline Xiaohongshu emoji `[笑哭R]` before the next `#tag` must never be eaten.
        let (decoded, names) =
            decode_topic_markup("#成都[笑哭R]#火锅[话题]#", &tags(&["成都", "火锅"]));
        assert_eq!(decoded, "#成都[笑哭R]#火锅");
        assert_eq!(names, tags(&["火锅"]));
    }

    #[test]
    fn preserves_brackets_and_spaces_inside_topic_names() {
        let (decoded, names) = decode_topic_markup(
            "#2026 vlog[话题]# #我的[日常][话题]#",
            &tags(&["2026 vlog", "我的[日常]"]),
        );
        assert_eq!(decoded, "#2026 vlog #我的[日常]");
        assert_eq!(names, tags(&["2026 vlog", "我的[日常]"]));
    }
}
