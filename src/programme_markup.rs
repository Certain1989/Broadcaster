// SPDX-FileCopyrightText: html2pango contributors
// SPDX-FileCopyrightText: 2026 Broadcaster contributors
// SPDX-License-Identifier: GPL-3.0-or-later

//! Sanitize programme descriptions and keep the simple HTML-to-Pango conversion
//! formerly provided by html2pango 0.6.0.
//!
//! The converter is adapted from html2pango's GPL-3.0-or-later `markup` and
//! `markup_from_raw` functions. The sanitizer is the maintained ammonia 4.x
//! release, with its default allowlist and no CSS/SVG extensions.

use std::{
    collections::{HashMap, HashSet},
    sync::LazyLock,
};

use regex::Regex;

static TOKENS: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(concat![
        r"<p>|</p>|",
        r"<br>|",
        r"<b>|</b>|",
        r"<strong>|</strong>|",
        r"<code>|</code>|",
        r"<i>|</i>|",
        r"<sub>|</sub>|",
        r"<sup>|</sup>|",
        r"<em>|</em>|",
        r#"<a(?: href="(?P<href>[^"]*)")?>|</a>|"#,
        r"<|>|",
        r"&nbsp;|",
        r#"https?://[^\s,)("<>]+"#,
    ])
    .expect("valid programme markup pattern")
});

/// Convert untrusted HTML into safe, simple Pango markup.
pub fn markup(input: &str) -> String {
    let sanitized = ammonia::Builder::new()
        .link_rel(None)
        .tag_attributes(HashMap::from([("a", HashSet::from(["href"]))]))
        .generic_attributes(HashSet::new())
        .url_schemes(HashSet::from(["http", "https"]))
        .url_relative(ammonia::UrlRelative::Deny)
        .clean(input)
        .to_string();
    markup_from_sanitized(&sanitized)
}

/// A bare address ends before an escaped angle bracket, a non-breaking space
/// or the punctuation of the sentence around it.
fn bare_url(matched: &str) -> &str {
    let end = ["&lt;", "&gt;", "&nbsp;"]
        .iter()
        .filter_map(|entity| matched.find(entity))
        .min()
        .unwrap_or(matched.len());
    matched[..end].trim_end_matches(['.', '!', '?', ':', '\''])
}

fn markup_from_sanitized(input: &str) -> String {
    let input = input.trim();
    let mut output = String::with_capacity(input.len());
    let mut cursor = 0;
    // The sanitizer balances tags and never nests links. Pango rejects a link
    // without a target, so such a link is reduced to its text.
    let mut open_link = false;
    while let Some(captures) = TOKENS.captures_at(input, cursor) {
        let token = captures.get(0).expect("matched capture");
        output.push_str(&input[cursor..token.start()]);
        cursor = token.end();
        match token.as_str() {
            "<p>" | "</p>" => {}
            "<br>" => output.push('\n'),
            "<b>" | "<strong>" => output.push_str("<b>"),
            "</b>" | "</strong>" => output.push_str("</b>"),
            "<code>" => output.push_str("<tt>"),
            "</code>" => output.push_str("</tt>"),
            "<i>" | "<em>" => output.push_str("<i>"),
            "</i>" | "</em>" => output.push_str("</i>"),
            tag @ ("<sub>" | "</sub>" | "<sup>" | "</sup>") => output.push_str(tag),
            "</a>" => {
                if std::mem::take(&mut open_link) {
                    output.push_str("</a>");
                }
            }
            "<" => output.push_str("&lt;"),
            ">" => output.push_str("&gt;"),
            "&nbsp;" => output.push('\u{a0}'),
            tag if tag.starts_with("<a") => {
                if let Some(href) = captures.name("href") {
                    let href = href
                        .as_str()
                        .replace("&nbsp;", "%C2%A0")
                        .replace('<', "&lt;")
                        .replace('>', "&gt;");
                    output.push_str(&format!(r#"<a href="{href}">"#));
                    open_link = true;
                }
            }
            address => {
                let url = bare_url(address);
                cursor = token.start() + url.len();
                if open_link {
                    output.push_str(url);
                } else {
                    output.push_str(&format!(r#"<a href="{url}">{url}</a>"#));
                }
            }
        }
    }
    output.push_str(&input[cursor..]);
    output
}

#[cfg(test)]
mod tests {
    use super::markup;

    #[test]
    fn retains_existing_description_formatting() {
        assert_eq!(markup("this is parsed"), "this is parsed");
        assert_eq!(
            markup("<p><strong>this <i>is &sanitized<f;><unsupported/></i></strong></p>"),
            "<b>this <i>is &amp;sanitized</i></b>"
        );
        assert_eq!(markup("<code>Text</code>"), "<tt>Text</tt>");
        assert_eq!(markup("a<br>b"), "a\nb");
        assert_eq!(markup("one&nbsp;two"), "one\u{a0}two");
    }

    #[test]
    fn keeps_uri_linkification_and_escapes_unsupported_markup() {
        assert_eq!(
            markup("go to: https://gnome.org"),
            r#"go to: <a href="https://gnome.org">https://gnome.org</a>"#
        );
        assert_eq!(
            markup("this is <span>a tag</span>"),
            "this is &lt;span&gt;a tag&lt;/span&gt;"
        );
    }

    #[test]
    fn rejects_unsafe_css_svg_and_script_attributes() {
        let input = r#"<b>Bold programme</b><span style="color:red">Text</span><svg><a><animateMotion attributeName="href" to="javascript:alert(1)"></animateMotion></a></svg><script>alert(1)</script>"#;
        let rendered = markup(input);
        assert!(rendered.contains("<b>Bold programme</b>"));
        assert!(!rendered.contains("style="));
        assert!(!rendered.contains("javascript:"));
        assert!(!rendered.contains("animateMotion"));
        assert!(!rendered.contains("<script"));
        assert!(!rendered.contains("alert(1)"));
    }

    #[test]
    fn escapes_broken_markup_and_untrusted_angle_brackets() {
        let rendered = markup("<b>safe</b><unknown attr='x'>text</unknown>");
        assert!(rendered.contains("<b>safe</b>"));
        assert!(!rendered.contains("<unknown"));
    }

    /// GtkLabel handles links itself and gives everything else to Pango.
    fn assert_valid(rendered: &str) {
        let without_links = regex::Regex::new(r#"<a href="[^"<>]*">|</a>"#)
            .unwrap()
            .replace_all(rendered, "")
            .into_owned();
        adw::gtk::pango::parse_markup(&without_links, '\0')
            .unwrap_or_else(|error| panic!("{rendered}: {error}"));
    }

    #[test]
    fn a_bare_address_ends_before_the_next_tag() {
        for (input, expected) in [
            (
                "<p>More: https://example.org/a</p><p>Next</p>",
                r#"More: <a href="https://example.org/a">https://example.org/a</a>Next"#,
            ),
            (
                "<b>https://example.org/?a=1&amp;b=2</b>",
                r#"<b><a href="https://example.org/?a=1&amp;b=2">https://example.org/?a=1&amp;b=2</a></b>"#,
            ),
            (
                "&lt;https://example.org&gt; end",
                r#"&lt;<a href="https://example.org">https://example.org</a>&gt; end"#,
            ),
            (
                "See https://example.org/a.",
                r#"See <a href="https://example.org/a">https://example.org/a</a>."#,
            ),
            (
                "https://example.org/a&nbsp;https://example.org/b",
                "<a href=\"https://example.org/a\">https://example.org/a</a>\u{a0}<a href=\"https://example.org/b\">https://example.org/b</a>",
            ),
        ] {
            let rendered = markup(input);
            assert_eq!(rendered, expected);
            assert_valid(&rendered);
        }
    }

    #[test]
    fn keeps_web_links_and_reduces_other_links_to_text() {
        for (input, expected) in [
            (
                r#"<a href="https://example.org/a?b=1&amp;c=2" title="x" target="_blank">More</a>"#,
                r#"<a href="https://example.org/a?b=1&amp;c=2">More</a>"#,
            ),
            (
                r#"<a href="https://example.org">https://example.org</a>"#,
                r#"<a href="https://example.org">https://example.org</a>"#,
            ),
            (r#"<a href="javascript:alert(1)">Text</a>"#, "Text"),
            (r#"<a href="/relative">Text</a>"#, "Text"),
            (r#"<a href="file:///etc/hosts">Text</a>"#, "Text"),
            (r#"<p lang="de">Text</p>"#, "Text"),
        ] {
            let rendered = markup(input);
            assert_eq!(rendered, expected);
            assert_valid(&rendered);
        }
    }
}
