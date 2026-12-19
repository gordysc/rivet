//! Extracts plain-text Open Graph, Twitter Card, and HTML head metadata from an HTML document.

use html5gum::{DefaultEmitter, Token, Tokenizer};
use rivet_core::links::{MAX_DESCRIPTION_LEN, MAX_SITE_NAME_LEN, MAX_TITLE_LEN, MAX_URL_LEN};

/// Metadata extracted from a fetched HTML page before any preview image is downloaded.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(crate) struct PageMetadata {
    /// Plain-text site name (`og:site_name`), clamped to [`MAX_SITE_NAME_LEN`].
    pub site_name: Option<String>,
    /// Plain-text title (`og:title` > `twitter:title` > `<title>`), clamped to [`MAX_TITLE_LEN`].
    pub title: Option<String>,
    /// Plain-text summary (`og:description` > `twitter:description` > `<meta name="description">`),
    /// clamped to [`MAX_DESCRIPTION_LEN`].
    pub description: Option<String>,
    /// Raw image URL from `og:image` / `twitter:image`, clamped to [`MAX_URL_LEN`].
    pub image_url: Option<String>,
}

impl PageMetadata {
    /// Returns `true` when at least one user-visible field was found.
    #[must_use]
    pub(crate) fn has_content(&self) -> bool {
        self.title.is_some() || self.description.is_some() || self.image_url.is_some()
    }
}

/// Scans `html` with a WHATWG HTML5 tokenizer and extracts preview metadata.
///
/// Priority order:
/// - Site name: `og:site_name`
/// - Title: `og:title`, then `twitter:title`, then `<title>`
/// - Description: `og:description`, then `twitter:description`, then `<meta name="description">`
/// - Image: `og:image:secure_url`, then `og:image`, then `og:image:url`, then `twitter:image`,
///   then `twitter:image:src`
///
/// HTML character references (named and numeric) are decoded by `html5gum`, control characters are
/// stripped, whitespace is collapsed, and every value is clamped to its character limit.
#[must_use]
pub(crate) fn extract_metadata(html: &str) -> PageMetadata {
    let mut emitter = DefaultEmitter::default();
    // Enable HTML5 RCDATA/RAWTEXT/ScriptData state transitions so `<title>` decodes entities and
    // fake `<meta>` strings inside `<script>` or `<style>` are never parsed as tags.
    emitter.naively_switch_states(true);

    let mut og_site_name: Option<String> = None;
    let mut og_title: Option<String> = None;
    let mut twitter_title: Option<String> = None;
    let mut html_title: Option<String> = None;

    let mut og_desc: Option<String> = None;
    let mut twitter_desc: Option<String> = None;
    let mut meta_desc: Option<String> = None;

    let mut og_image_secure: Option<String> = None;
    let mut og_image: Option<String> = None;
    let mut og_image_url: Option<String> = None;
    let mut twitter_image: Option<String> = None;
    let mut twitter_image_src: Option<String> = None;

    let mut in_title = false;
    let mut title_buf = String::new();
    let mut saw_head = false;

    for Ok(token) in Tokenizer::new_with_emitter(html, emitter) {
        match token {
            Token::StartTag(tag) => {
                let name = tag.name.as_slice();
                if name == b"head" {
                    saw_head = true;
                } else if name == b"body" {
                    // Metadata belongs in `<head>`; stop before scanning large body content.
                    break;
                } else if name == b"title" {
                    if html_title.is_none() && !tag.self_closing {
                        in_title = true;
                        title_buf.clear();
                    }
                } else if name == b"meta" {
                    let key = tag
                        .attributes
                        .get(b"property".as_slice())
                        .or_else(|| tag.attributes.get(b"name".as_slice()))
                        .map(|v| String::from_utf8_lossy(v.as_slice()).trim().to_ascii_lowercase());
                    let content = tag.attributes.get(b"content".as_slice()).map(|v| String::from_utf8_lossy(v.as_slice()).into_owned());
                    if let (Some(key), Some(content)) = (key, content) {
                        match key.as_str() {
                            "og:site_name" => set_once(&mut og_site_name, clean_text(&content, MAX_SITE_NAME_LEN)),
                            "og:title" => set_once(&mut og_title, clean_text(&content, MAX_TITLE_LEN)),
                            "twitter:title" => set_once(&mut twitter_title, clean_text(&content, MAX_TITLE_LEN)),
                            "og:description" => set_once(&mut og_desc, clean_text(&content, MAX_DESCRIPTION_LEN)),
                            "twitter:description" => set_once(&mut twitter_desc, clean_text(&content, MAX_DESCRIPTION_LEN)),
                            "description" => set_once(&mut meta_desc, clean_text(&content, MAX_DESCRIPTION_LEN)),
                            "og:image:secure_url" => set_once(&mut og_image_secure, clean_url_attr(&content)),
                            "og:image" => set_once(&mut og_image, clean_url_attr(&content)),
                            "og:image:url" => set_once(&mut og_image_url, clean_url_attr(&content)),
                            "twitter:image" => set_once(&mut twitter_image, clean_url_attr(&content)),
                            "twitter:image:src" => set_once(&mut twitter_image_src, clean_url_attr(&content)),
                            _ => {}
                        }
                    }
                }
            }
            Token::EndTag(tag) => {
                let name = tag.name.as_slice();
                if name == b"title" && in_title {
                    in_title = false;
                    set_once(&mut html_title, clean_text(&title_buf, MAX_TITLE_LEN));
                    title_buf.clear();
                } else if name == b"head" && saw_head {
                    break;
                }
            }
            Token::String(s) if in_title => {
                // Bound accumulation inside `<title>` even on hostile multi-kilobyte titles.
                if title_buf.len() < MAX_TITLE_LEN * 8 {
                    title_buf.push_str(&String::from_utf8_lossy(s.as_slice()));
                }
            }
            _ => {}
        }
    }
    if in_title {
        set_once(&mut html_title, clean_text(&title_buf, MAX_TITLE_LEN));
    }

    PageMetadata {
        site_name: og_site_name,
        title: og_title.or(twitter_title).or(html_title),
        description: og_desc.or(twitter_desc).or(meta_desc),
        image_url: og_image_secure.or(og_image).or(og_image_url).or(twitter_image).or(twitter_image_src),
    }
}

/// Keeps the first non-empty value seen for a metadata field.
fn set_once(slot: &mut Option<String>, value: Option<String>) {
    if slot.is_none() {
        *slot = value;
    }
}

/// Normalizes `raw` to single-line plain text: strips control characters, collapses runs of
/// whitespace to single spaces, trims, and clamps to at most `max_chars` Unicode scalar values.
pub(crate) fn clean_text(raw: &str, max_chars: usize) -> Option<String> {
    let mut out = String::new();
    let mut count = 0usize;
    let mut pending_space = false;

    for ch in raw.chars() {
        if ch.is_whitespace() {
            if count > 0 {
                pending_space = true;
            }
            continue;
        }
        if ch.is_control() {
            continue;
        }
        if pending_space {
            if count + 1 >= max_chars {
                break;
            }
            out.push(' ');
            count += 1;
            pending_space = false;
        }
        if count >= max_chars {
            break;
        }
        out.push(ch);
        count += 1;
    }

    let trimmed = out.trim();
    (!trimmed.is_empty()).then(|| trimmed.to_owned())
}

/// Trims an image URL attribute, rejects control characters, and enforces [`MAX_URL_LEN`].
fn clean_url_attr(raw: &str) -> Option<String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() || trimmed.chars().any(char::is_control) || trimmed.chars().count() > MAX_URL_LEN {
        return None;
    }
    Some(trimmed.to_owned())
}

/// Unit tests for Open Graph, Twitter Card, `<title>`, entity decoding, script isolation, and clamping.
#[cfg(test)]
mod tests {
    use super::*;

    /// Open Graph takes priority over Twitter Card, which takes priority over HTML `<title>` and description.
    #[test]
    fn precedence_prefers_og_then_twitter_then_html() {
        let og = r#"<!doctype html><html><head>
            <title>HTML Title</title>
            <meta name="description" content="HTML desc">
            <meta name="twitter:title" content="Twitter Title">
            <meta name="twitter:description" content="Twitter desc">
            <meta name="twitter:image" content="https://example.com/tw.png">
            <meta property="og:site_name" content="Acme Docs">
            <meta property="og:title" content="OG Title">
            <meta property="og:description" content="OG desc">
            <meta property="og:image" content="https://example.com/og.png">
        </head><body></body></html>"#;
        assert_eq!(
            extract_metadata(og),
            PageMetadata {
                site_name: Some("Acme Docs".into()),
                title: Some("OG Title".into()),
                description: Some("OG desc".into()),
                image_url: Some("https://example.com/og.png".into()),
            }
        );

        let twitter = r#"<html><head>
            <title>HTML Title</title>
            <meta name="description" content="HTML desc">
            <meta name="twitter:title" content="Twitter Title">
            <meta name="twitter:description" content="Twitter desc">
            <meta name="twitter:image" content="/img/card.jpg">
        </head></html>"#;
        assert_eq!(
            extract_metadata(twitter),
            PageMetadata {
                site_name: None,
                title: Some("Twitter Title".into()),
                description: Some("Twitter desc".into()),
                image_url: Some("/img/card.jpg".into()),
            }
        );

        let fallback = r#"<html><head>
            <title>  Plain   Title  </title>
            <meta name="description" content="Plain description">
        </head></html>"#;
        assert_eq!(
            extract_metadata(fallback),
            PageMetadata {
                site_name: None,
                title: Some("Plain Title".into()),
                description: Some("Plain description".into()),
                image_url: None,
            }
        );
    }

    /// Named and numeric HTML entities decode to plain text, control bytes vanish, and tags in scripts are ignored.
    #[test]
    fn decodes_entities_ignores_scripts_and_clamps_lengths() {
        let long_desc = "a".repeat(MAX_DESCRIPTION_LEN + 100);
        let html = format!(
            r#"<html><head>
                <script>var s = '<meta property="og:title" content="Injected">';</script>
                <title>Tom &amp; Jerry &#x27;26 &mdash; <b>Literal</b></title>
                <meta property="og:description" content="{long_desc}">
                <meta property="og:site_name" content="Line1&#10;Line2&#09;End">
            </head><body><meta property="og:title" content="Body Tag"></body></html>"#
        );
        let meta = extract_metadata(&html);
        assert_eq!(meta.site_name.as_deref(), Some("Line1 Line2 End"));
        assert_eq!(meta.title.as_deref(), Some("Tom & Jerry '26 — <b>Literal</b>"));
        assert_eq!(meta.description.as_ref().map(|d| d.chars().count()), Some(MAX_DESCRIPTION_LEN));
    }
}
