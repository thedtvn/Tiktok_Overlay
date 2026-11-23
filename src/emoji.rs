//! TikTok chat emoji: `[code]` shortcodes in comment text and sticker emotes sent with a chat.

use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use std::sync::{Arc, LazyLock};

/// A sticker / emote image placed inside a chat comment (TikTok `EmoteData`).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct InlineEmote {
    /// Character index into the comment where the emote sits (0 = before the first character,
    /// `chars().count()` = at the end).
    pub pos: usize,
    /// HTTPS image URL, when TikTok sent one.
    pub url: Option<String>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Piece {
    Text(String),
    Svg(&'static str),
    Remote(String),
    Missing,
}

macro_rules! svg_codes {
    ($(($code:literal, $emoji:literal)),+ $(,)?) => {
        const SVG_CODES: &[(&str, &str, &[u8])] = &[
            $(($code, $emoji, include_bytes!(concat!("../assets/tiktok-emojis/", $code, ".svg")))),+
        ];
    };
}
svg_codes!(
    ("smile", "🙂"),
    ("happy", "😁"),
    ("angry", "😠"),
    ("cry", "😭"),
    ("embarrassed", "😳"),
    ("surprised", "😯"),
    ("wronged", "🥺"),
    ("shout", "😆"),
    ("flushed", "😳"),
    ("yummy", "😋"),
    ("complacent", "😌"),
    ("drool", "🤤"),
    ("scream", "😱"),
    ("weep", "😢"),
    ("speechless", "🤭"),
    ("funnyface", "🤪"),
    ("laughwithtears", "😂"),
    ("wicked", "😏"),
    ("facewithrollingeyes", "🙄"),
    ("sulk", "😒"),
    ("thinking", "🤔"),
    ("lovely", "🥰"),
    ("greedy", "🤑"),
    ("wow", "😮"),
    ("joyful", "😄"),
    ("hehe", "😬"),
    ("slap", "🤚"),
    ("tears", "🥲"),
    ("stun", "😵"),
    ("cute", "😊"),
    ("blink", "😉"),
    ("disdain", "😑"),
    ("astonish", "😲"),
    ("rage", "😡"),
    ("cool", "😎"),
    ("excited", "🤩"),
    ("proud", "😤"),
    ("smileface", "😃"),
    ("evil", "😈"),
    ("angel", "😇"),
    ("laugh", "😆"),
    ("pride", "😌"),
    ("nap", "😴"),
    ("loveface", "😍"),
    ("awkward", "😅"),
    ("shock", "😨"),
);

fn lookup(code: &str) -> Option<(&'static str, &'static str, bool)> {
    if let Some(&(name, emoji, _)) = SVG_CODES.iter().find(|(name, _, _)| *name == code) {
        return Some((name, emoji, true));
    }
    let emoji = match code {
        "thumb" => "👍",
        "laughcry" => "😂",
        "heart" => "❤️",
        "rose" => "🌹",
        "clap" => "👏",
        "fire" => "🔥",
        "kiss" => "😘",
        "ok" => "👌",
        "pray" => "🙏",
        "100" => "💯",
        "sad" => "😞",
        "love" => "😍",
        "gift" => "🎁",
        "flower" => "🌸",
        "star" => "⭐",
        _ => return None,
    };
    Some(("", emoji, false))
}

fn push_text(pieces: &mut Vec<Piece>, text: &str) {
    if text.is_empty() {
        return;
    }
    if let Some(Piece::Text(last)) = pieces.last_mut() {
        last.push_str(text);
    } else {
        pieces.push(Piece::Text(text.to_owned()));
    }
}

// Scan an uninterrupted text segment; emotes split segments at their character positions.
fn append_text(pieces: &mut Vec<Piece>, text: &str, unicode_only: bool) {
    let mut rest = text;
    while let Some(start) = rest.find('[') {
        push_text(pieces, &rest[..start]);
        rest = &rest[start..];
        let Some(end) = rest.find(']') else {
            break;
        };
        let code = &rest[1..end];
        if !code.is_empty()
            && code.len() <= 32
            && code.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'_')
        {
            if let Some((name, emoji, svg)) = lookup(&code.to_ascii_lowercase()) {
                if svg && !unicode_only {
                    pieces.push(Piece::Svg(name));
                } else {
                    push_text(pieces, emoji);
                }
                rest = &rest[end + 1..];
                continue;
            }
        }
        // Consume only the opening bracket so a later nested shortcode can still match.
        push_text(pieces, "[");
        rest = &rest[1..];
    }
    push_text(pieces, rest);
}

/// The emotes (stickers) of a TikTok chat message, placed by character index in `comment`
/// (clamped to its length). The image URL is the first HTTPS one TikTok listed.
pub fn from_proto(
    comment: &str,
    list: &[piratetok_live_rs::structs::proto::EmoteData],
) -> Vec<InlineEmote> {
    let len = comment.chars().count();
    list.iter()
        .map(|e| InlineEmote {
            pos: usize::try_from(e.place_in_comment).unwrap_or(0).min(len),
            url: e
                .emote
                .as_ref()
                .and_then(|d| d.image.as_ref())
                .and_then(|image| {
                    image
                        .url_list
                        .iter()
                        .find(|url| url.starts_with("https://") && url.len() <= 4096)
                        .cloned()
                }),
        })
        .collect()
}

/// Stored form of a message's emotes (`chats.emotes`): a JSON array, `None` when there are none.
pub fn to_json(emotes: &[InlineEmote]) -> Option<String> {
    if emotes.is_empty() {
        None
    } else {
        serde_json::to_string(emotes).ok()
    }
}

/// Emotes back from `chats.emotes`; missing or unreadable JSON means none.
pub fn from_json(json: Option<&str>) -> Vec<InlineEmote> {
    json.and_then(|s| serde_json::from_str(s).ok())
        .unwrap_or_default()
}

/// Split a message into text, shortcode images, and position-ordered inline emotes.
pub fn pieces(text: &str, emotes: &[InlineEmote]) -> Vec<Piece> {
    let mut positions: Vec<_> = text.char_indices().map(|(i, _)| i).collect();
    positions.push(text.len());
    let mut ordered: Vec<_> = emotes.iter().collect();
    ordered.sort_by_key(|emote| emote.pos.min(positions.len() - 1));
    let mut result = Vec::new();
    let mut offset = 0;
    for emote in ordered {
        let end = positions[emote.pos.min(positions.len() - 1)];
        append_text(&mut result, &text[offset..end], false);
        result.push(match &emote.url {
            Some(url) => Piece::Remote(url.clone()),
            None => Piece::Missing,
        });
        offset = end;
    }
    append_text(&mut result, &text[offset..], false);
    result
}

/// Convert known shortcode names to Unicode for selectable text.
pub fn to_unicode(text: &str) -> String {
    let mut result = Vec::new();
    append_text(&mut result, text, true);
    match result.pop() {
        Some(Piece::Text(text)) => text,
        _ => String::new(),
    }
}

/// True when there is no visible text and no inline emotes.
pub fn is_blank(text: &str, emotes: &[InlineEmote]) -> bool {
    text.trim().is_empty() && emotes.is_empty()
}

/// Retrieve a cached embedded TikTok SVG image by code.
pub fn svg_image(code: &str) -> Option<Arc<gpui_kit::Image>> {
    static IMAGES: LazyLock<HashMap<&'static str, Arc<gpui_kit::Image>>> = LazyLock::new(|| {
        SVG_CODES
            .iter()
            .map(|&(code, _, bytes)| {
                (
                    code,
                    Arc::new(gpui_kit::Image::from_bytes(
                        gpui_kit::ImageFormat::Svg,
                        bytes.to_vec(),
                    )),
                )
            })
            .collect()
    });
    IMAGES.get(code).cloned()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn live_shortcodes_and_mixed_text() {
        assert_eq!(
            pieces("[thumb][thumb]", &[]),
            vec![Piece::Text("👍👍".into())]
        );
        assert_eq!(
            pieces("@Tờ my 🌱 [thumb][thumb]", &[]),
            vec![Piece::Text("@Tờ my 🌱 👍👍".into())]
        );
        assert_eq!(
            pieces("hi [smile] there", &[]),
            vec![
                Piece::Text("hi ".into()),
                Piece::Svg("smile"),
                Piece::Text(" there".into())
            ]
        );
        assert_eq!(pieces("[Smile]", &[]), vec![Piece::Svg("smile")]);
    }

    #[test]
    fn invalid_shortcodes_remain_literal() {
        for text in [
            "[foo]",
            "[",
            "[]",
            "[abcdefghijklmnopqrstuvwxyzabcdefg]",
            "[a-b]",
        ] {
            assert_eq!(pieces(text, &[]), vec![Piece::Text(text.into())]);
        }
    }

    #[test]
    fn emote_positions_and_order() {
        let emotes = vec![
            InlineEmote {
                pos: 99,
                url: Some("end".into()),
            },
            InlineEmote {
                pos: 1,
                url: Some("middle".into()),
            },
            InlineEmote { pos: 0, url: None },
            InlineEmote {
                pos: 1,
                url: Some("second".into()),
            },
            InlineEmote {
                pos: 2,
                url: Some("at-end".into()),
            },
        ];
        assert_eq!(
            pieces("🌱a", &emotes),
            vec![
                Piece::Missing,
                Piece::Text("🌱".into()),
                Piece::Remote("middle".into()),
                Piece::Remote("second".into()),
                Piece::Text("a".into()),
                Piece::Remote("end".into()),
                Piece::Remote("at-end".into())
            ]
        );
        assert_eq!(
            pieces("", &emotes[..2]),
            vec![Piece::Remote("end".into()), Piece::Remote("middle".into())]
        );
    }

    #[test]
    fn unicode_and_blank() {
        assert_eq!(to_unicode("[Smile] [heart] [foo]"), "🙂 ❤️ [foo]");
        assert!(is_blank(" \n\t", &[]));
        assert!(!is_blank("x", &[]));
        assert!(!is_blank("", &[InlineEmote { pos: 0, url: None }]));
    }

    #[test]
    fn embedded_svg_assets_and_images() {
        assert_eq!(SVG_CODES.len(), 46);
        for (code, _, bytes) in SVG_CODES {
            assert!(!bytes.is_empty(), "{code}");
            assert!(
                std::str::from_utf8(bytes).unwrap().contains("<svg"),
                "{code}"
            );
        }
        assert!(svg_image("smile").is_some());
        assert!(svg_image("thumb").is_none());
    }
}
