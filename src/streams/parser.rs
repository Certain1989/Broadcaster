// SPDX-FileCopyrightText: 2026 Broadcaster contributors
// SPDX-License-Identifier: GPL-3.0-or-later

//! Pure, bounded M3U parsing. Never render untrusted playlist values in diagnostics.
use gettextrs::gettext;
use std::{borrow::Cow, collections::BTreeSet, fmt};

use reqwest::Url;

use super::model::{normalize_facet, FacetDimension, IncomingChannel, Region};

pub(crate) const MAX_PLAYLIST_BYTES: usize = 32 * 1024 * 1024;
pub(crate) const MAX_CANDIDATES: usize = 50_000;
pub(crate) const MAX_LINE_BYTES: usize = 64 * 1024;
pub(crate) const MAX_ATTRIBUTE_BYTES: usize = 4 * 1024;
pub(crate) const MAX_URL_BYTES: usize = 8 * 1024;
const MAX_WARNINGS: usize = 16;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum ParseError {
    BodyTooLarge,
    InvalidUtf8,
    InvalidOrigin,
    TooManyCandidates,
    HlsManifest,
    NoPlayableChannels,
}

impl fmt::Display for ParseError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&match self {
            Self::BodyTooLarge => gettext("playlist body exceeds limit"),
            Self::InvalidUtf8 => gettext("playlist is not valid UTF-8"),
            Self::InvalidOrigin => gettext("playlist origin is not a valid HTTP(S) URL"),
            Self::TooManyCandidates => gettext("playlist contains too many candidate channels"),
            Self::HlsManifest => gettext("HLS manifest is not an IPTV channel catalogue"),
            Self::NoPlayableChannels => gettext("playlist contains no playable HTTP(S) channels"),
        })
    }
}

impl std::error::Error for ParseError {}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum WarningKind {
    InvalidAttribute,
    OversizedAttribute,
    InvalidMetadata,
    InvalidFacet,
    InvalidStreamUrl,
    InvalidLogoUrl,
    InvalidReferer,
    OversizedLine,
    IncompleteEntry,
    LegacyEncoding,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct ParseWarning {
    pub kind: WarningKind,
    pub count: usize,
}

/// Canonical parsed-playlist representation; no duplicate import model or identity algorithm.
pub(crate) struct ParsedPlaylist {
    pub channels: Vec<IncomingChannel>,
    // Test-verified parse limits, skipped-entry counts and privacy-safe
    // diagnostics remain part of the parse contract even when UI only reads
    // channels. Do not discard their negative-test oracles for a lint.
    #[allow(dead_code)]
    pub candidates: usize,
    #[allow(dead_code)]
    pub skipped: usize,
    #[allow(dead_code)]
    pub source_label: Option<String>,
    /// Aggregated, bounded and deliberately free of user-controlled text.
    #[allow(dead_code)]
    pub warnings: Vec<ParseWarning>,
}

impl ParsedPlaylist {
    /// At least one line was read as Windows-1252, which can only be a guess.
    pub fn uses_legacy_encoding(&self) -> bool {
        self.warnings
            .iter()
            .any(|warning| warning.kind == WarningKind::LegacyEncoding)
    }
}

#[derive(Default)]
struct Metadata {
    title: Option<String>,
    tvg_id: Option<String>,
    tvg_name: Option<String>,
    group_title: Option<String>,
    logo_url: Option<String>,
    channel_number: Option<String>,
    region_code: Option<String>,
    region_label: Option<String>,
    languages: BTreeSet<String>,
    countries: BTreeSet<String>,
    user_agent: Option<String>,
    referer: Option<String>,
}

#[derive(Default)]
struct Diagnostics {
    skipped: usize,
    warnings: Vec<ParseWarning>,
}

impl Diagnostics {
    fn warn(&mut self, kind: WarningKind) {
        if let Some(warning) = self.warnings.iter_mut().find(|w| w.kind == kind) {
            warning.count = warning.count.saturating_add(1);
        } else if self.warnings.len() < MAX_WARNINGS {
            self.warnings.push(ParseWarning { kind, count: 1 });
        }
    }

    fn skip(&mut self, kind: WarningKind) {
        self.skipped = self.skipped.saturating_add(1);
        self.warn(kind);
    }
}

/// Tags that only a media or master manifest carries. Channel lists may use
/// other `#EXT-X-` lines, such as session data, as provider metadata.
fn is_hls_manifest_tag(line: &str) -> bool {
    const TAGS: &[&str] = &[
        "VERSION",
        "TARGETDURATION",
        "MEDIA-SEQUENCE",
        "DISCONTINUITY-SEQUENCE",
        "DISCONTINUITY",
        "PLAYLIST-TYPE",
        "ENDLIST",
        "I-FRAMES-ONLY",
        "BYTERANGE",
        "KEY",
        "MAP",
        "PART",
        "PART-INF",
        "PRELOAD-HINT",
        "SERVER-CONTROL",
        "SKIP",
        "STREAM-INF",
        "I-FRAME-STREAM-INF",
        "MEDIA",
    ];
    line.strip_prefix("#EXT-X-").is_some_and(|rest| {
        let name = rest.split(':').next().unwrap_or(rest).trim_end();
        TAGS.contains(&name)
    })
}

/// Older tools write Western European playlists as Windows-1252, which is also
/// what web standards read for "Latin-1". Lines that are valid UTF-8 are kept, so
/// one damaged line does not garble the rest. Returns `None` for binary data,
/// UTF-16 and files that are marked as UTF-8.
fn decode_legacy(bytes: &[u8], diagnostics: &mut Diagnostics) -> Option<String> {
    /// Characters for the bytes 0x80 to 0x9F. NUL marks the undefined ones.
    const HIGH: [char; 32] = [
        '€', '\0', '‚', 'ƒ', '„', '…', '†', '‡', 'ˆ', '‰', 'Š', '‹', 'Œ', '\0', 'Ž', '\0', '\0',
        '‘', '’', '“', '”', '•', '–', '—', '˜', '™', 'š', '›', 'œ', '\0', 'ž', 'Ÿ',
    ];
    if bytes.starts_with(&[0xff, 0xfe]) || bytes.starts_with(&[0xfe, 0xff]) {
        return None;
    }
    if bytes
        .iter()
        .any(|b| (*b < b' ' && !matches!(b, b'\t' | b'\n' | b'\r')) || *b == 0x7f)
    {
        return None;
    }
    let mut text = String::with_capacity(bytes.len() + bytes.len() / 8);
    // The same line ends as in `parse_playlist`.
    for line in bytes.split_inclusive(|b| matches!(b, b'\n' | b'\r')) {
        if let Ok(line) = std::str::from_utf8(line) {
            text.push_str(line);
            continue;
        }
        diagnostics.warn(WarningKind::LegacyEncoding);
        for byte in line {
            text.push(match byte {
                0x80..=0x9f => match HIGH[usize::from(byte - 0x80)] {
                    '\0' => return None,
                    ch => ch,
                },
                // The other bytes equal their Unicode code point.
                _ => char::from(*byte),
            });
        }
    }
    Some(text)
}

/// Kodi and similar players accept request headers behind the address, for
/// example `https://host/live|User-Agent=Name&Referer=https%3A%2F%2Fhost%2F`.
/// Returns the address alone and the two supported headers. A `|` that does not
/// introduce such options belongs to the address.
fn split_link_headers(raw: &str) -> (&str, Option<String>, Option<String>) {
    const KNOWN: &[&str] = &[
        "user-agent",
        "referer",
        "referrer",
        "origin",
        "cookie",
        "authorization",
        "accept",
        "accept-language",
        "accept-encoding",
        "connection",
        "x-forwarded-for",
        "x-requested-with",
        "verifypeer",
        "seekable",
    ];
    let Some((address, options)) = raw.split_once('|') else {
        return (raw, None, None);
    };
    let key = |option: &str| option.split_once('=').map(|(key, _)| key.trim().to_owned());
    let is_one_of = |names: &[&str], key: &str| names.iter().any(|n| key.eq_ignore_ascii_case(n));
    let keys: Vec<Option<String>> = options.split('&').map(key).collect();
    // Either the list starts with a well-known option, or it consists only of
    // options and one of them is a header that is used below.
    let starts_known = keys[0].as_deref().is_some_and(|key| is_one_of(KNOWN, key));
    let is_name = |key: &str| {
        !key.is_empty()
            && key
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.'))
    };
    let is_option_list = keys.iter().all(|key| key.as_deref().is_some_and(is_name))
        && keys
            .iter()
            .flatten()
            .any(|key| is_one_of(&["user-agent", "referer", "referrer"], key));
    if !starts_known && !is_option_list {
        return (raw, None, None);
    }
    let (mut user_agent, mut referer) = (None, None);
    for option in options.split('&') {
        let Some((key, value)) = option.split_once('=') else {
            continue;
        };
        let target = match key.trim().to_ascii_lowercase().as_str() {
            "user-agent" => &mut user_agent,
            "referer" | "referrer" => &mut referer,
            // Other headers are neither stored nor sent.
            _ => continue,
        };
        let value = adw::glib::Uri::unescape_string(value, None::<&str>)
            .map_or_else(|| value.to_owned(), |value| value.to_string());
        *target = Some(value);
    }
    (address.trim_end(), user_agent, referer)
}

/// A stored address without the headers behind it, and these headers in the form
/// that a new import would store.
pub(super) fn stored_link(raw: &str) -> (&str, Option<String>, Option<String>) {
    let mut unused = Diagnostics::default();
    let (address, user_agent, referer) = split_link_headers(raw);
    (
        address,
        user_agent.and_then(|value| bounded_text(&value, 1024, &mut unused)),
        referer
            .and_then(|value| bounded_text(&value, MAX_URL_BYTES, &mut unused))
            .and_then(|value| media_url(&value, None)),
    )
}

/// `base_origin=None` means a local M3U file: only absolute HTTP(S) media
/// addresses are accepted. `Some(final_playlist_url)` allows HTTP(S)-relative
/// media and logo addresses. The caller must supply the final redirect target.
pub(crate) fn parse_playlist(
    bytes: &[u8],
    base_origin: Option<&str>,
) -> Result<ParsedPlaylist, ParseError> {
    if bytes.len() > MAX_PLAYLIST_BYTES {
        return Err(ParseError::BodyTooLarge);
    }
    let base = match base_origin {
        Some(origin) => Some(validate_base(origin)?),
        None => None,
    };
    let mut diagnostics = Diagnostics::default();
    let marked = bytes.strip_prefix(&[0xef, 0xbb, 0xbf]);
    let text = match std::str::from_utf8(marked.unwrap_or(bytes)) {
        Ok(text) => Cow::Borrowed(text),
        Err(_) if marked.is_some() => return Err(ParseError::InvalidUtf8),
        Err(_) => {
            Cow::Owned(decode_legacy(bytes, &mut diagnostics).ok_or(ParseError::InvalidUtf8)?)
        }
    };

    let mut channels = Vec::new();
    let mut candidates = 0usize;
    let mut pending = Metadata::default();
    let mut has_extinf = false;
    let mut group_hint: Option<String> = None;
    let mut source_label = None;

    for raw_line in text.split(['\n', '\r']) {
        let line = raw_line.trim();
        if is_hls_manifest_tag(line) {
            return Err(ParseError::HlsManifest);
        }
        if raw_line.len() > MAX_LINE_BYTES {
            // An overlong line is not retained or echoed, even in a warning.
            diagnostics.skip(WarningKind::OversizedLine);
            pending = Metadata::default();
            has_extinf = false;
            group_hint = None;
            continue;
        }
        if line.is_empty() {
            continue;
        }
        if let Some(body) = line.strip_prefix("#EXTINF:") {
            if has_extinf {
                diagnostics.skip(WarningKind::IncompleteEntry);
            }
            pending = Metadata::default();
            parse_extinf(body, &mut pending, &mut diagnostics);
            has_extinf = true;
            continue;
        }
        if let Some(group) = line.strip_prefix("#EXTGRP:") {
            group_hint = bounded_text(group, 256, &mut diagnostics);
            continue;
        }
        if let Some(value) = line.strip_prefix("#PLAYLIST:") {
            if source_label.is_none() {
                source_label = bounded_text(value, 128, &mut diagnostics);
            }
            continue;
        }
        if let Some(header) = line.strip_prefix("#EXTM3U") {
            if source_label.is_none() && !header.is_empty() {
                let mut label = Metadata::default();
                parse_attributes(header, &mut label, &mut diagnostics, true);
                source_label = label.title;
            }
            continue;
        }
        if let Some(option) = line.strip_prefix("#EXTVLCOPT:") {
            if let Some((key, value)) = option.split_once('=') {
                // Only recognized headers are retained as data. No mpv flag passthrough.
                if key.len() <= 64 && value.len() <= MAX_ATTRIBUTE_BYTES {
                    assign_attribute(key.trim(), value.trim(), &mut pending, &mut diagnostics);
                } else {
                    diagnostics.warn(WarningKind::OversizedAttribute);
                }
            }
            continue;
        }
        if line.starts_with('#') {
            continue;
        }

        candidates += 1;
        if candidates > MAX_CANDIDATES {
            return Err(ParseError::TooManyCandidates);
        }
        let metadata = std::mem::take(&mut pending);
        has_extinf = false;
        let hint = group_hint.take();
        match build_channel(
            line,
            candidates as u32,
            metadata,
            hint,
            base.as_ref(),
            &mut diagnostics,
        ) {
            Some(channel) => channels.push(channel),
            None => diagnostics.skip(WarningKind::InvalidStreamUrl),
        }
    }
    if has_extinf {
        diagnostics.skip(WarningKind::IncompleteEntry);
    }
    if channels.is_empty() {
        return Err(ParseError::NoPlayableChannels);
    }
    Ok(ParsedPlaylist {
        channels,
        candidates,
        skipped: diagnostics.skipped,
        source_label,
        warnings: diagnostics.warnings,
    })
}

fn validate_base(raw: &str) -> Result<Url, ParseError> {
    if !valid_absolute_media_url(raw) {
        return Err(ParseError::InvalidOrigin);
    }
    Url::parse(raw).map_err(|_| ParseError::InvalidOrigin)
}

fn unsafe_url_text(s: &str) -> bool {
    s.is_empty()
        || s.bytes().any(|b| b <= b' ' || b == b'\\' || b == 0x7f)
        || s.contains("$(")
        || s.contains("${")
        || s.contains('`')
}

/// Do not let WHATWG URL normalization repair malformed HTTP authorities.
fn explicit_http_authority(raw: &str) -> bool {
    (raw.get(..7)
        .is_some_and(|prefix| prefix.eq_ignore_ascii_case("http://"))
        || raw
            .get(..8)
            .is_some_and(|prefix| prefix.eq_ignore_ascii_case("https://")))
        && raw
            .split_once("://")
            .is_some_and(|(_, host)| !host.starts_with('/'))
}

fn allowed_url(url: &Url) -> bool {
    matches!(url.scheme(), "http" | "https") && url.host().is_some()
}

/// Exactly the same raw-URL admission used for absolute M3U media entries.
/// URL::parse alone may normalize an invalid authority, whitespace or a
/// backslash; restored DB rows must not bypass the parser's textual checks.
pub(super) fn valid_absolute_media_url(raw: &str) -> bool {
    raw.len() <= MAX_URL_BYTES
        && !unsafe_url_text(raw)
        && explicit_http_authority(raw)
        && Url::parse(raw).is_ok_and(|url| allowed_url(&url))
}

fn media_url(raw: &str, base: Option<&Url>) -> Option<String> {
    let raw = raw.trim();
    if raw.len() > MAX_URL_BYTES || unsafe_url_text(raw) {
        return None;
    }
    if let Ok(url) = Url::parse(raw) {
        // Keep the original absolute string, including every auth query token;
        // parsing or normalizing it for storage could alter the playlist identity key.
        return (allowed_url(&url) && valid_absolute_media_url(raw)).then(|| raw.to_owned());
    }
    let base = base?;
    let url = base.join(raw).ok()?;
    (allowed_url(&url) && url.as_str().len() <= MAX_URL_BYTES).then(|| url.to_string())
}

fn build_channel(
    raw_url: &str,
    order: u32,
    mut metadata: Metadata,
    group_hint: Option<String>,
    base: Option<&Url>,
    diagnostics: &mut Diagnostics,
) -> Option<IncomingChannel> {
    let (address, user_agent, referer) = split_link_headers(raw_url);
    let stream_url = media_url(address, base)?;
    // These belong to exactly this address, so they win over separate lines.
    if let Some(value) = user_agent {
        metadata.user_agent = bounded_text(&value, 1024, diagnostics);
    }
    if let Some(value) = referer {
        metadata.referer = bounded_text(&value, MAX_URL_BYTES, diagnostics);
    }
    let imported_name = metadata
        .title
        .take()
        .or_else(|| metadata.tvg_name.clone())
        .unwrap_or_else(|| format!("Channel {order}"));
    let logo_url = metadata.logo_url.and_then(|url| {
        let parsed = media_url(&url, base);
        if parsed.is_none() {
            diagnostics.warn(WarningKind::InvalidLogoUrl);
        }
        parsed
    });
    let referer = metadata.referer.and_then(|url| {
        let parsed = media_url(&url, base);
        if parsed.is_none() {
            diagnostics.warn(WarningKind::InvalidReferer);
        }
        parsed
    });
    let region = if metadata.region_code.is_some() || metadata.region_label.is_some() {
        Some(Region {
            code: metadata.region_code,
            label: metadata.region_label,
        })
    } else {
        None
    };
    let channel = IncomingChannel {
        order,
        imported_name,
        stream_url,
        tvg_id: metadata.tvg_id,
        tvg_name: metadata.tvg_name,
        group_title: metadata.group_title.or(group_hint),
        logo_url,
        channel_number: metadata.channel_number,
        region,
        languages: metadata.languages,
        countries: metadata.countries,
        user_agent: metadata.user_agent,
        referer,
    };
    if channel.validate().is_err() {
        diagnostics.warn(WarningKind::InvalidMetadata);
        return None;
    }
    Some(channel)
}

fn bounded_text(raw: &str, max: usize, diagnostics: &mut Diagnostics) -> Option<String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return None;
    }
    if trimmed.len() > max || trimmed.chars().any(char::is_control) {
        diagnostics.warn(WarningKind::InvalidMetadata);
        return None;
    }
    Some(trimmed.to_owned())
}

fn parse_extinf(raw: &str, metadata: &mut Metadata, diagnostics: &mut Diagnostics) {
    let mut in_quotes = false;
    let mut escaped = false;
    let mut comma = None;
    for (i, ch) in raw.char_indices() {
        if in_quotes && escaped {
            escaped = false;
            continue;
        }
        match ch {
            '\\' if in_quotes => escaped = true,
            '"' => in_quotes = !in_quotes,
            ',' if !in_quotes => {
                comma = Some(i);
                break;
            }
            _ => {}
        }
    }
    if in_quotes {
        diagnostics.warn(WarningKind::InvalidAttribute);
    }
    let (header, title) = if let Some(at) = comma {
        (&raw[..at], Some(&raw[at + 1..]))
    } else {
        (raw, None)
    };
    if let Some(title) = title {
        metadata.title = bounded_text(title, 512, diagnostics);
    }
    let header = header.trim();
    if let Some(at) = header.find(char::is_whitespace) {
        parse_attributes(&header[at..], metadata, diagnostics, false);
    } else if header.contains('=') {
        parse_attributes(header, metadata, diagnostics, false);
    }
}

/// Tokenize key=value pairs with whitespace, quoted commas and escaped quotes.
/// The entire input is already line-bounded and each retained value is 4 KiB max.
fn parse_attributes(
    input: &str,
    metadata: &mut Metadata,
    diagnostics: &mut Diagnostics,
    playlist_header: bool,
) {
    let data = input.as_bytes();
    let mut pos = 0;
    while pos < data.len() {
        while pos < data.len() && data[pos].is_ascii_whitespace() {
            pos += 1;
        }
        if pos == data.len() {
            break;
        }
        let key_start = pos;
        while pos < data.len() && !data[pos].is_ascii_whitespace() && data[pos] != b'=' {
            pos += 1;
        }
        let key_end = pos;
        while pos < data.len() && data[pos].is_ascii_whitespace() {
            pos += 1;
        }
        if pos == data.len() || data[pos] != b'=' {
            // A lone word is not an attribute; resume at the next token.
            if pos == key_start {
                pos += 1;
            }
            diagnostics.warn(WarningKind::InvalidAttribute);
            continue;
        }
        pos += 1;
        while pos < data.len() && data[pos].is_ascii_whitespace() {
            pos += 1;
        }
        let mut value = String::new();
        let mut oversized = false;
        let mut terminated = true;
        if pos < data.len() && data[pos] == b'"' {
            pos += 1;
            terminated = false;
            while pos < data.len() {
                if data[pos] == b'"' {
                    pos += 1;
                    terminated = true;
                    break;
                }
                let ch = if data[pos] == b'\\'
                    && pos + 1 < data.len()
                    && (data[pos + 1] == b'"' || data[pos + 1] == b'\\')
                {
                    pos += 1;
                    let ch = char::from(data[pos]);
                    pos += 1;
                    ch
                } else {
                    let ch = input[pos..].chars().next().expect("valid UTF-8");
                    pos += ch.len_utf8();
                    ch
                };
                if value.len() + ch.len_utf8() <= MAX_ATTRIBUTE_BYTES {
                    value.push(ch);
                } else {
                    oversized = true;
                }
            }
        } else {
            let start = pos;
            while pos < data.len() && !data[pos].is_ascii_whitespace() {
                pos += 1;
            }
            let span = &input[start..pos];
            if span.len() > MAX_ATTRIBUTE_BYTES {
                oversized = true;
            } else {
                value.push_str(span);
            }
        }
        if !terminated {
            diagnostics.warn(WarningKind::InvalidAttribute);
            break;
        }
        if oversized {
            diagnostics.warn(WarningKind::OversizedAttribute);
            continue;
        }
        let key = &input[key_start..key_end];
        if key.len() > 64 || !key.is_ascii() {
            diagnostics.warn(WarningKind::InvalidAttribute);
            continue;
        }
        if playlist_header {
            if key.eq_ignore_ascii_case("name") {
                metadata.title = bounded_text(&value, 128, diagnostics);
            }
        } else {
            assign_attribute(key, &value, metadata, diagnostics);
        }
    }
}

fn assign_attribute(
    key: &str,
    value: &str,
    metadata: &mut Metadata,
    diagnostics: &mut Diagnostics,
) {
    let key = key.to_ascii_lowercase();
    match key.as_str() {
        "tvg-id" => metadata.tvg_id = bounded_text(value, 512, diagnostics),
        "tvg-name" => metadata.tvg_name = bounded_text(value, 512, diagnostics),
        "tvg-logo" => metadata.logo_url = bounded_text(value, MAX_URL_BYTES, diagnostics),
        "group-title" => metadata.group_title = bounded_text(value, 256, diagnostics),
        "tvg-chno" => metadata.channel_number = bounded_text(value, 64, diagnostics),
        "tvg-region-code" | "region-code" => {
            metadata.region_code = bounded_text(value, 64, diagnostics);
        }
        "tvg-region" | "tvg-region-label" | "region-label" => {
            metadata.region_label = bounded_text(value, 128, diagnostics);
        }
        "tvg-language" => parse_facets(
            value,
            FacetDimension::Language,
            &mut metadata.languages,
            diagnostics,
        ),
        "tvg-country" => parse_facets(
            value,
            FacetDimension::Country,
            &mut metadata.countries,
            diagnostics,
        ),
        "user-agent" | "http-user-agent" => {
            metadata.user_agent = bounded_text(value, 1024, diagnostics);
        }
        "referer" | "referrer" | "http-referrer" | "http-referer" => {
            metadata.referer = bounded_text(value, MAX_URL_BYTES, diagnostics);
        }
        _ => {} // In particular, never interpret arbitrary EXTVLCOPT directives.
    }
}

fn parse_facets(
    raw: &str,
    dimension: FacetDimension,
    values: &mut BTreeSet<String>,
    diagnostics: &mut Diagnostics,
) {
    for token in raw.split(';') {
        match normalize_facet(token, dimension) {
            Ok(value) if values.len() < 64 || values.contains(&value) => {
                values.insert(value);
            }
            _ => diagnostics.warn(WarningKind::InvalidFacet),
        }
    }
}
