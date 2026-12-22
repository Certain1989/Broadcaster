// SPDX-FileCopyrightText: 2026 Broadcaster contributors
// SPDX-License-Identifier: GPL-3.0-or-later

//! Portable, bounded XMLTV parsing. Input streams and trust decisions are
//! supplied by separate platform/network/file adapters. XML never performs I/O.
use super::limits;
pub use super::limits::StreamingLimits;
use super::model::{bounded_text, EpgError, GuideChannel, GuideSnapshot, LimitKind, Programme};
use flate2::read::MultiGzDecoder;
use quick_xml::{
    events::{BytesStart, Event},
    Reader,
};
use regex::Regex;
use std::sync::LazyLock;
use std::{
    collections::BTreeMap,
    io::{self, BufRead, BufReader, Cursor, Read},
    sync::{
        atomic::{AtomicBool, Ordering},
        Arc,
    },
};
use time::{Date, Month, PrimitiveDateTime, Time, UtcOffset};

const MAX_WIRE: usize = 16 * 1024 * 1024;
const MAX_EXPANDED: usize = 128 * 1024 * 1024;
const MAX_ELEMENT_TEXT: usize = 1024 * 1024;
const MAX_CHANNELS: usize = 10_000;
const MAX_PROGRAMMES: usize = 250_000;

#[derive(Clone, Copy, Debug)]
pub struct ParseLimits {
    pub max_wire_bytes: usize,
    pub max_expanded_bytes: usize,
    pub max_ratio: usize,
    pub max_depth: usize,
}

impl Default for ParseLimits {
    fn default() -> Self {
        Self {
            max_wire_bytes: MAX_WIRE,
            max_expanded_bytes: MAX_EXPANDED,
            max_ratio: 100,
            max_depth: 64,
        }
    }
}

/// The source adapter supplies only explicitly approved bytes or a bounded
/// stream, never XMLTV-provided URLs. A 16 MiB wire quota is enforced even if
/// the original source does not disclose Content-Length.
pub fn decode_xmltv<R: BufRead>(
    input: R,
    source_id: &str,
    retrieved_utc: i64,
    gzip: bool,
    limits: ParseLimits,
    cancelled: &AtomicBool,
) -> Result<GuideSnapshot, EpgError> {
    if !bounded_text(source_id, 64)
        || limits.max_wire_bytes == 0
        || limits.max_wire_bytes > MAX_WIRE
        || limits.max_expanded_bytes == 0
        || limits.max_expanded_bytes > MAX_EXPANDED
        || limits.max_ratio == 0
        || limits.max_ratio > 100
        || limits.max_depth == 0
        || limits.max_depth > 64
    {
        return Err(EpgError::InvalidInput);
    }
    // Cancellation is observed between bounded reads, not during a blocking
    // adapter read; transport timeouts/abort are the source adapter's duty.
    let mut input = input;
    let mut wire = Vec::new();
    let mut chunk = [0u8; 8192];
    loop {
        if cancelled.load(Ordering::Relaxed) {
            return Err(EpgError::Cancelled);
        }
        let remaining = limits.max_wire_bytes - wire.len();
        let requested = chunk.len().min(remaining + 1);
        let bytes = input
            .read(&mut chunk[..requested])
            .map_err(|_| EpgError::InvalidInput)?;
        if cancelled.load(Ordering::Relaxed) {
            return Err(EpgError::Cancelled);
        }
        if bytes == 0 {
            break;
        }
        if bytes > remaining {
            return Err(EpgError::OverLimit);
        }
        wire.extend_from_slice(&chunk[..bytes]);
    }
    if wire.is_empty() {
        return Err(EpgError::InvalidInput);
    }
    let decoder: Box<dyn Read + '_> = if gzip {
        if !wire.starts_with(&[0x1f, 0x8b]) {
            return Err(EpgError::InvalidInput);
        }
        Box::new(MultiGzDecoder::new(Cursor::new(wire.as_slice())))
    } else {
        Box::new(Cursor::new(wire.as_slice()))
    };
    let expanded_cap = limits.max_expanded_bytes.min(
        wire.len()
            .checked_mul(limits.max_ratio)
            .ok_or(EpgError::OverLimit)?,
    );
    let exceeded = Arc::new(AtomicBool::new(false));
    let limited = LimitedRead {
        inner: decoder,
        remaining: expanded_cap,
        exceeded: exceeded.clone(),
    };
    let result = parse_xml_stream(
        BufReader::new(limited),
        source_id,
        retrieved_utc,
        limits.max_depth,
        cancelled,
    );
    if exceeded.load(Ordering::Relaxed) {
        return Err(EpgError::OverLimit);
    }
    result.map_err(|error| match error {
        EpgError::Capacity(_) => EpgError::OverLimit,
        other => other,
    })
}

/// Detects over-cap data rather than synthesizing EOF at exactly the quota.
struct LimitedRead<R> {
    inner: R,
    remaining: usize,
    exceeded: Arc<AtomicBool>,
}
impl<R: Read> Read for LimitedRead<R> {
    fn read(&mut self, output: &mut [u8]) -> io::Result<usize> {
        if output.is_empty() {
            return Ok(0);
        }
        if self.remaining == 0 {
            let mut probe = [0u8; 1];
            if self.inner.read(&mut probe)? == 0 {
                return Ok(0);
            }
            self.exceeded.store(true, Ordering::Relaxed);
            return Err(io::Error::new(io::ErrorKind::InvalidData, "EPG byte limit"));
        }
        let allowed = output.len().min(self.remaining);
        let n = self.inner.read(&mut output[..allowed])?;
        self.remaining -= n;
        Ok(n)
    }
}

#[derive(Default)]
struct PendingChannel {
    id: String,
    display_name: Option<String>,
    display_name_truncated: bool,
}
#[derive(Default)]
struct PendingProgramme {
    channel: String,
    start_utc: Option<i64>,
    stop_utc: Option<i64>,
    title: Option<String>,
    subtitle: Option<String>,
    description: Option<String>,
    description_truncated: bool,
    title_truncated: bool,
    subtitle_truncated: bool,
    omit_c1: bool,
    title_c1: bool,
}

/// Compact provenance for display fields shortened by the streaming parser.
/// Required to reject ambiguous SQLite duplicate-key collisions.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct ProgrammeTruncation {
    pub title: bool,
    pub subtitle: bool,
    pub description: bool,
}

impl ProgrammeTruncation {
    pub fn any(self) -> bool {
        self.title || self.subtitle || self.description
    }
}

/// A validation-only signal; the invalid title/description and optional metadata
/// are never forwarded to the retained-programme insertion callback.
#[derive(Debug)]
pub(crate) struct OmittedProgrammeIdentity {
    pub source_id: String,
    pub channel_id: String,
    pub start_utc: i64,
    pub stop_utc: i64,
    pub title: String,
}

#[derive(Default)]
struct ParseState {
    tags: Vec<String>,
    text_bytes: Vec<usize>,
    seen_root: bool,
    channels: Vec<GuideChannel>,
    channel_lookup: BTreeMap<String, (String, bool)>,
    channel_declarations: usize,
    programmes: Vec<Programme>,
    channel: Option<PendingChannel>,
    programme: Option<PendingProgramme>,
    programme_count: usize,
    truncated_descriptions: usize,
    truncated_titles: usize,
    truncated_subtitles: usize,
    truncated_channel_names: usize,
    last_programme_truncation: ProgrammeTruncation,
    last_programme_c1: bool,
    allow_c1_omission: bool,
    allow_description_truncation: bool,
    allow_display_truncation: bool,
    max_channels: usize,
    max_programmes: usize,
    capturing: Option<String>,
}

// Uniform decoded-scalar rule for element text and *every* attribute value.
// Only direct programme title/description text can opt into the bounded C1
// omission path. Attributes and all other fields stay strictly validated.
fn forbidden_xml_control(c: char, direct_omittable_field: bool) -> bool {
    let u = c as u32;
    (u < 0x20 && c != '\n' && c != '\t' && c != '\r')
        || u == 0x7f
        || ((0x80..=0x9f).contains(&u) && !direct_omittable_field)
}

fn attributes(tag: &BytesStart<'_>) -> Result<BTreeMap<String, String>, EpgError> {
    let mut attributes = BTreeMap::new();
    for item in tag.attributes().with_checks(true) {
        let item = item.map_err(|_| EpgError::InvalidInput)?;
        if attributes.len() >= 32 {
            return Err(EpgError::Capacity(LimitKind::Attributes));
        }
        let key: &str = item.key.as_ref();
        // Retain the pre-0.42 decoded-entity semantics without silently
        // normalizing whitespace inside user-supplied channel identities.
        let value =
            quick_xml::escape::unescape(item.value.as_ref()).map_err(|_| EpgError::InvalidInput)?;
        // Validate decoded values even when the attribute is not interpreted.
        // An XML attribute is never eligible for direct-desc C1 omission.
        if value.chars().any(|c| forbidden_xml_control(c, false)) {
            return Err(EpgError::InvalidInput);
        }
        if key.starts_with("xmlns") && value.contains("www.w3.org/2001/XInclude") {
            return Err(EpgError::InvalidInput);
        }
        if key.len() > 512 || value.len() > MAX_ELEMENT_TEXT {
            return Err(EpgError::Capacity(LimitKind::Attributes));
        }
        attributes.insert(key.to_owned(), value.into_owned());
    }
    Ok(attributes)
}

/// Append only a complete UTF-8 prefix. Even after reaching the bound,
/// subsequent text, CDATA and numeric references are still fully parsed and
/// checked against the independent decoded XML-element text budget.
fn append_bounded(value: &mut String, text: &str, maximum: usize, truncated: &mut bool) {
    if *truncated {
        return;
    }
    let remaining = maximum.saturating_sub(value.len());
    if text.len() <= remaining {
        value.push_str(text);
    } else {
        let mut end = remaining;
        while !text.is_char_boundary(end) {
            end -= 1;
        }
        value.push_str(&text[..end]);
        *truncated = true;
    }
}

impl ParseState {
    fn begin(&mut self, tag: &BytesStart<'_>, max_depth: usize) -> Result<(), EpgError> {
        let name = tag.name().as_ref().to_owned();
        // Namespace/XInclude processing is deliberately not enabled. Do not
        // silently interpret or dereference namespaced "include" elements.
        if name.contains(':') {
            return Err(EpgError::InvalidInput);
        }
        let a = attributes(tag)?;
        if self.tags.is_empty() {
            if self.seen_root || name != "tv" {
                return Err(EpgError::InvalidInput);
            }
            self.seen_root = true;
        } else if self.tags.len() == 1 && self.tags[0] == "tv" {
            match name.as_str() {
                "channel" => {
                    if self.channel_declarations >= self.max_channels {
                        return Err(EpgError::Capacity(LimitKind::Channels));
                    }
                    self.channel_declarations += 1;
                    let id = a.get("id").cloned().ok_or(EpgError::InvalidInput)?;
                    if !bounded_text(&id, 512) {
                        return Err(EpgError::InvalidInput);
                    }
                    self.channel = Some(PendingChannel {
                        id: id.trim().into(),
                        display_name: None,
                        display_name_truncated: false,
                    });
                }
                "programme" => {
                    self.programme_count += 1;
                    if self.programme_count > self.max_programmes {
                        return Err(EpgError::Capacity(LimitKind::Programmes));
                    }
                    self.programme = Some(PendingProgramme {
                        channel: a.get("channel").cloned().unwrap_or_default(),
                        start_utc: a.get("start").and_then(|s| parse_timestamp(s).ok()),
                        stop_utc: a.get("stop").and_then(|s| parse_timestamp(s).ok()),
                        ..Default::default()
                    });
                }
                _ => {}
            }
        } else if self.tags.len() == 2 && self.tags[0] == "tv" {
            if self.tags[1] == "channel" && name == "display-name" {
                if let Some(channel) = self.channel.as_mut() {
                    if channel.display_name.is_none() {
                        channel.display_name = Some(String::new());
                        self.capturing = Some(name.clone());
                    }
                }
            } else if self.tags[1] == "programme" {
                if let Some(p) = self.programme.as_mut() {
                    match name.as_str() {
                        "title" if p.title.is_none() => {
                            p.title = Some(String::new());
                            self.capturing = Some(name.clone());
                        }
                        "sub-title" if p.subtitle.is_none() => {
                            p.subtitle = Some(String::new());
                            self.capturing = Some(name.clone());
                        }
                        "desc" if p.description.is_none() => {
                            p.description = Some(String::new());
                            self.capturing = Some(name.clone());
                        }
                        _ => {}
                    }
                }
            }
        }
        self.tags.push(name);
        self.text_bytes.push(0);
        if self.tags.len() > max_depth {
            return Err(EpgError::Capacity(LimitKind::Depth));
        }
        Ok(())
    }

    fn add_text(&mut self, text: &str) -> Result<(), EpgError> {
        let direct_omittable_field = self.allow_c1_omission
            && self.tags.len() == 3
            && self.tags[0] == "tv"
            && self.tags[1] == "programme"
            && matches!(self.tags[2].as_str(), "title" | "desc");
        let mut contains_c1 = false;
        for c in text.chars() {
            if forbidden_xml_control(c, direct_omittable_field) {
                return Err(EpgError::InvalidInput);
            }
            contains_c1 |= (0x80..=0x9f).contains(&(c as u32));
        }
        if contains_c1 {
            if let Some(programme) = self.programme.as_mut() {
                programme.omit_c1 = true;
                programme.title_c1 |= self.tags[2] == "title";
            }
        }
        if self.tags.is_empty() {
            if !text.trim().is_empty() {
                return Err(EpgError::InvalidInput);
            }
            return Ok(());
        }
        // XMLTV permits formatting whitespace between its many records.
        // The root and the channel/programme containers can each contain
        // millions of individually small separators. Their *aggregate*
        // whitespace is not the text of one XML element. The expanded-byte
        // quota still bounds the total input, while leaf text stays limited.
        if self.tags.len() <= 2 && text.trim().is_empty() {
            return Ok(());
        }
        let used = self.text_bytes.last_mut().ok_or(EpgError::InvalidInput)?;
        *used = used
            .checked_add(text.len())
            .ok_or(EpgError::Capacity(LimitKind::XmlText))?;
        if *used > MAX_ELEMENT_TEXT {
            return Err(EpgError::Capacity(LimitKind::XmlText));
        }
        if self.tags.len() != 3
            || self.tags[0] != "tv"
            || self.capturing.as_deref() != self.tags.get(2).map(String::as_str)
        {
            return Ok(());
        }
        match (self.tags[1].as_str(), self.tags[2].as_str()) {
            ("channel", "display-name") => {
                if let Some(channel) = self.channel.as_mut() {
                    if let Some(name) = channel.display_name.as_mut() {
                        if self.allow_display_truncation {
                            append_bounded(name, text, 512, &mut channel.display_name_truncated);
                        } else {
                            name.push_str(text);
                            if name.len() > 512 {
                                return Err(EpgError::Capacity(LimitKind::ChannelName));
                            }
                        }
                    }
                }
            }
            ("programme", field) => {
                if let Some(p) = self.programme.as_mut() {
                    match field {
                        "desc" if self.allow_description_truncation => {
                            if let Some(value) = p.description.as_mut() {
                                append_bounded(value, text, 2048, &mut p.description_truncated);
                            }
                        }
                        "title" if self.allow_display_truncation => {
                            if let Some(value) = p.title.as_mut() {
                                append_bounded(value, text, 512, &mut p.title_truncated);
                            }
                        }
                        "sub-title" if self.allow_display_truncation => {
                            if let Some(value) = p.subtitle.as_mut() {
                                append_bounded(value, text, 512, &mut p.subtitle_truncated);
                            }
                        }
                        _ => {
                            let (value, max): (Option<&mut String>, usize) = match field {
                                "title" => (p.title.as_mut(), 512),
                                "sub-title" => (p.subtitle.as_mut(), 512),
                                "desc" => (p.description.as_mut(), 2048),
                                _ => (None, 0),
                            };
                            if let Some(value) = value {
                                value.push_str(text);
                                if value.len() > max {
                                    let reason = match field {
                                        "title" => LimitKind::Title,
                                        "sub-title" => LimitKind::Subtitle,
                                        "desc" => LimitKind::Description,
                                        _ => LimitKind::XmlText,
                                    };
                                    return Err(EpgError::Capacity(reason));
                                }
                            }
                        }
                    }
                }
            }
            _ => {}
        }
        Ok(())
    }

    fn end(&mut self, tag: &str, source_id: &str) -> Result<(), EpgError> {
        let name = self.tags.pop().ok_or(EpgError::InvalidInput)?;
        self.text_bytes.pop();
        if name != tag {
            return Err(EpgError::InvalidInput);
        }
        if self.capturing.as_deref() == Some(tag) {
            self.capturing = None;
        }
        if tag == "channel" && self.tags == ["tv"] {
            let c = self.channel.take().ok_or(EpgError::InvalidInput)?;
            let name = c.display_name.ok_or(EpgError::InvalidInput)?;
            if !bounded_text(&name, 512) {
                return Err(EpgError::InvalidInput);
            }
            let row = GuideChannel {
                source_id: source_id.to_owned(),
                channel_id: c.id,
                display_name: name.trim().into(),
            };
            if let Some((previous, was_truncated)) = self.channel_lookup.get(&row.channel_id) {
                // Two distinct full names can shorten to the same prefix.
                // Conservatively reject duplicate declarations involving a
                // shortened name instead of silently conflating identities.
                if *was_truncated || c.display_name_truncated || previous != &row.display_name {
                    return Err(EpgError::DuplicateChannel);
                }
            } else {
                self.channel_lookup.insert(
                    row.channel_id.clone(),
                    (row.display_name.clone(), c.display_name_truncated),
                );
                if c.display_name_truncated {
                    self.truncated_channel_names += 1;
                }
                self.channels.push(row);
            }
        }
        if tag == "programme" && self.tags == ["tv"] {
            let p = self.programme.take().ok_or(EpgError::InvalidInput)?;
            self.last_programme_c1 = p.omit_c1;
            self.last_programme_truncation = ProgrammeTruncation::default();
            let valid_interval = p
                .start_utc
                .zip(p.stop_utc)
                .is_some_and(|(start, stop)| start < stop && stop.saturating_sub(start) <= 86_400);
            let valid_title = p.title.as_deref().is_some_and(|title| {
                bounded_text(title, 512)
                    // A title with a Unicode C1 control can enter only the omission ledger.
                    // Preserve all other title bounds and disallowed controls.
                    || (p.title_c1
                        && !title.trim().is_empty()
                        && title.len() <= 512
                        && title.chars().all(|c| !forbidden_xml_control(c, true)))
            });
            // An ordinary incomplete XMLTV record is still silently skipped.
            // Once C1 omission has been requested, however, dropping an invalid
            // identity would evade omitted-key collision and channel-FK checks.
            // Fail the entire transaction instead of losing the C1 candidate.
            if p.omit_c1 && (!valid_interval || p.channel.is_empty() || !valid_title) {
                return Err(EpgError::InvalidInput);
            }
            if let (Some(start), Some(stop), Some(title)) = (p.start_utc, p.stop_utc, p.title) {
                if valid_interval && !p.channel.is_empty() && valid_title {
                    self.last_programme_truncation = ProgrammeTruncation {
                        title: p.title_truncated,
                        subtitle: p.subtitle_truncated,
                        description: p.description_truncated,
                    };
                    if p.title_truncated {
                        self.truncated_titles += 1;
                    }
                    if p.subtitle_truncated {
                        self.truncated_subtitles += 1;
                    }
                    if p.description_truncated {
                        self.truncated_descriptions += 1;
                    }
                    self.programmes.push(Programme {
                        source_id: source_id.to_owned(),
                        channel_id: p.channel,
                        start_utc: start,
                        stop_utc: stop,
                        title: title.trim().into(),
                        subtitle: p.subtitle,
                        description: p.description,
                    });
                }
            }
        }
        Ok(())
    }
}

fn parse_xml_stream<R: BufRead>(
    input: R,
    source_id: &str,
    retrieved_utc: i64,
    max_depth: usize,
    cancel: &AtomicBool,
) -> Result<GuideSnapshot, EpgError> {
    let mut reader = Reader::from_reader(input);
    reader.config_mut().check_end_names = true;
    let mut b = Vec::new();
    let mut state = ParseState {
        max_channels: MAX_CHANNELS,
        max_programmes: MAX_PROGRAMMES,
        ..ParseState::default()
    };
    loop {
        if cancel.load(Ordering::Relaxed) {
            return Err(EpgError::Cancelled);
        }
        let event = reader
            .read_event_into(&mut b)
            .map_err(|_| EpgError::InvalidInput)?;
        match event {
            Event::Start(tag) => state.begin(&tag, max_depth)?,
            Event::Empty(tag) => {
                let name = tag.name().as_ref().to_owned();
                state.begin(&tag, max_depth)?;
                state.end(&name, source_id)?;
            }
            Event::End(tag) => {
                state.end(tag.name().as_ref(), source_id)?;
            }
            Event::Text(text) => {
                // Reader 0.42 validates UTF-8 before constructing this event;
                // general references are handled independently below.
                state.add_text(text.as_ref())?;
            }
            Event::CData(text) => {
                // Reader 0.42 validates UTF-8 before constructing this event;
                // general references are handled independently below.
                state.add_text(text.as_ref())?;
            }
            Event::GeneralRef(entity) => {
                let replacement = match entity.as_ref() {
                    "amp" => '&',
                    "lt" => '<',
                    "gt" => '>',
                    "quot" => '"',
                    "apos" => '\'',
                    _ => entity
                        .resolve_char_ref()
                        .map_err(|_| EpgError::InvalidInput)?
                        .ok_or(EpgError::InvalidInput)?,
                };
                state.add_text(&replacement.to_string())?;
            }
            Event::Decl(decl) => {
                if state.seen_root {
                    return Err(EpgError::InvalidInput);
                }
                if let Some(encoding) = decl.encoding() {
                    let encoding = encoding.map_err(|_| EpgError::InvalidInput)?;
                    if !encoding.eq_ignore_ascii_case("utf-8") {
                        return Err(EpgError::InvalidInput);
                    }
                }
            }
            Event::DocType(_) | Event::PI(_) => return Err(EpgError::InvalidInput),
            Event::Comment(_) => {}
            Event::Eof => break,
        }
        b.clear();
    }
    if !state.seen_root || !state.tags.is_empty() {
        return Err(EpgError::InvalidInput);
    }
    state.programmes.sort();
    state.programmes.dedup();
    if state.channels.is_empty()
        || state.programmes.is_empty()
        || !state.programmes.iter().any(|p| p.stop_utc > retrieved_utc)
    {
        return Err(EpgError::InvalidSchedule);
    }
    let known = state
        .channels
        .iter()
        .map(|c| c.channel_id.as_str())
        .collect::<std::collections::BTreeSet<_>>();
    if state
        .programmes
        .iter()
        .any(|p| !known.contains(p.channel_id.as_str()))
    {
        return Err(EpgError::MissingChannel);
    }
    Ok(GuideSnapshot {
        source_id: source_id.to_owned(),
        channels: state.channels,
        programmes: state.programmes,
        retrieved_utc,
    })
}

/// Full XMLTV programme schedule preserves numeric source offsets in UTC.
pub fn parse_timestamp(raw: &str) -> Result<i64, EpgError> {
    let raw = raw.trim();
    if raw.len() < 15 || !raw.is_ascii() {
        return Err(EpgError::InvalidInput);
    }
    let stamp = raw.get(..14).ok_or(EpgError::InvalidInput)?;
    if !stamp.bytes().all(|b| b.is_ascii_digit()) {
        return Err(EpgError::InvalidInput);
    }
    let number = |start, end| -> Result<u8, EpgError> {
        stamp[start..end]
            .parse()
            .map_err(|_| EpgError::InvalidInput)
    };
    let year: i32 = stamp[0..4].parse().map_err(|_| EpgError::InvalidInput)?;
    let month = Month::try_from(number(4, 6)?).map_err(|_| EpgError::InvalidInput)?;
    let date =
        Date::from_calendar_date(year, month, number(6, 8)?).map_err(|_| EpgError::InvalidInput)?;
    let time = Time::from_hms(number(8, 10)?, number(10, 12)?, number(12, 14)?)
        .map_err(|_| EpgError::InvalidInput)?;
    let offset = raw[14..].trim();
    let utc_offset = if offset == "Z" {
        UtcOffset::UTC
    } else {
        let bytes = offset.as_bytes();
        if bytes.len() != 5
            || !matches!(bytes[0], b'+' | b'-')
            || !bytes[1..].iter().all(|b| b.is_ascii_digit())
        {
            return Err(EpgError::InvalidInput);
        }
        let hour: i8 = offset[1..3].parse().map_err(|_| EpgError::InvalidInput)?;
        let minutes: i8 = offset[3..5].parse().map_err(|_| EpgError::InvalidInput)?;
        if hour > 14 || minutes > 59 || (hour == 14 && minutes != 0) {
            return Err(EpgError::InvalidInput);
        }
        let sign = if bytes[0] == b'+' { 1 } else { -1 };
        UtcOffset::from_hms(sign * hour, sign * minutes, 0).map_err(|_| EpgError::InvalidInput)?
    };
    let epoch = PrimitiveDateTime::new(date, time)
        .assume_offset(utc_offset)
        .unix_timestamp();
    let lower = Date::from_calendar_date(2000, Month::January, 1)
        .map_err(|_| EpgError::InvalidInput)?
        .midnight()
        .assume_utc()
        .unix_timestamp();
    let upper = Date::from_calendar_date(2100, Month::January, 1)
        .map_err(|_| EpgError::InvalidInput)?
        .midnight()
        .assume_utc()
        .unix_timestamp();
    if epoch < lower || epoch > upper {
        return Err(EpgError::InvalidInput);
    }
    Ok(epoch)
}

/// Parser counts validated rows; the SQLite importer reconciles deduplication
/// before returning these statistics to the UI.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct StreamedRows {
    pub channels: usize,
    pub programmes: usize,
    /// Accepted programmes with a shortened synopsis.
    pub truncated_descriptions: usize,
    pub truncated_titles: usize,
    pub truncated_subtitles: usize,
    pub truncated_channel_names: usize,
    /// Conflicting repeated-row occurrences, not unique programme identities.
    pub conflicting_duplicate_rows: usize,
    /// Otherwise-valid programme elements omitted for C1 in direct title or description.
    pub omitted_c1_programmes: usize,
    /// Programmes that name a channel which the guide does not declare.
    pub skipped_unknown_channel: usize,
}

struct MeasuredRead<R> {
    input: R,
    seen: std::rc::Rc<std::cell::Cell<usize>>,
    exceeded: std::rc::Rc<std::cell::Cell<Option<LimitKind>>>,
    cap_kind: LimitKind,
    cap: usize,
    ratio: Option<(std::rc::Rc<std::cell::Cell<usize>>, usize)>,
}
impl<R: Read> Read for MeasuredRead<R> {
    fn read(&mut self, buffer: &mut [u8]) -> io::Result<usize> {
        if buffer.is_empty() {
            return Ok(0);
        }
        let used = self.seen.get();
        let available = self.cap.saturating_sub(used);
        if available == 0 {
            let mut probe = [0_u8; 1];
            if self.input.read(&mut probe)? == 0 {
                return Ok(0);
            }
            self.exceeded.set(Some(self.cap_kind));
            return Err(io::Error::new(io::ErrorKind::InvalidData, "XMLTV capacity"));
        }
        let requested = buffer.len().min(available);
        let n = self.input.read(&mut buffer[..requested])?;
        let total = used.saturating_add(n);
        self.seen.set(total);
        if let Some((wire, max_ratio)) = &self.ratio {
            // Check on every decoder read, not merely at EOF. Decoded bytes
            // cannot outrun inspected compressed bytes by an unbounded factor.
            if total > wire.get().saturating_mul(*max_ratio) {
                self.exceeded.set(Some(LimitKind::Ratio));
                return Err(io::Error::new(
                    io::ErrorKind::InvalidData,
                    "XMLTV expansion",
                ));
            }
        }
        Ok(n)
    }
}

/// Unlike the legacy snapshot API, this never constructs a whole-guide Vec.
/// The caller commits rows transactionally, and must verify referential
/// integrity before publication. An error must discard its transaction.
#[expect(
    clippy::too_many_arguments,
    reason = "parser limits, cancellation and two independent sinks form one bounded streaming operation"
)]
pub fn decode_xmltv_rows<R: BufRead>(
    input: R,
    source_id: &str,
    retrieved_utc: i64,
    gzip: bool,
    limits: StreamingLimits,
    cancelled: &AtomicBool,
    on_channel: impl FnMut(GuideChannel) -> Result<(), EpgError>,
    on_programme: impl FnMut(Programme, ProgrammeTruncation) -> Result<(), EpgError>,
) -> Result<StreamedRows, EpgError> {
    decode_xmltv_rows_internal(
        input,
        source_id,
        retrieved_utc,
        gzip,
        limits,
        cancelled,
        on_channel,
        on_programme,
        |_, _| Err(EpgError::InvalidInput),
        false,
    )
}

/// Only the transactional importer opts in to validated C1 omission events.
#[expect(
    clippy::too_many_arguments,
    reason = "streaming parser with a separate validation sink"
)]
pub(crate) fn decode_xmltv_rows_omitting_c1<R: BufRead>(
    input: R,
    source_id: &str,
    retrieved_utc: i64,
    gzip: bool,
    limits: StreamingLimits,
    cancelled: &AtomicBool,
    on_channel: impl FnMut(GuideChannel) -> Result<(), EpgError>,
    on_programme: impl FnMut(Programme, ProgrammeTruncation) -> Result<(), EpgError>,
    on_omitted: impl FnMut(OmittedProgrammeIdentity, ProgrammeTruncation) -> Result<(), EpgError>,
) -> Result<StreamedRows, EpgError> {
    decode_xmltv_rows_internal(
        input,
        source_id,
        retrieved_utc,
        gzip,
        limits,
        cancelled,
        on_channel,
        on_programme,
        on_omitted,
        true,
    )
}

#[expect(
    clippy::too_many_arguments,
    reason = "streaming parser with separate validated sinks"
)]
fn decode_xmltv_rows_internal<R: BufRead>(
    input: R,
    source_id: &str,
    retrieved_utc: i64,
    gzip: bool,
    limits: StreamingLimits,
    cancelled: &AtomicBool,
    on_channel: impl FnMut(GuideChannel) -> Result<(), EpgError>,
    on_programme: impl FnMut(Programme, ProgrammeTruncation) -> Result<(), EpgError>,
    on_omitted: impl FnMut(OmittedProgrammeIdentity, ProgrammeTruncation) -> Result<(), EpgError>,
    allow_c1_omission: bool,
) -> Result<StreamedRows, EpgError> {
    use std::{cell::Cell, rc::Rc};
    let ceiling = limits::PRODUCTION;
    if !bounded_text(source_id, 64)
        || limits.compressed_bytes == 0
        || limits.compressed_bytes > ceiling.compressed_bytes
        || limits.expanded_bytes == 0
        || limits.expanded_bytes > ceiling.expanded_bytes
        || limits.ratio == 0
        || limits.ratio > ceiling.ratio
        || limits.channels == 0
        || limits.channels > ceiling.channels
        || limits.programmes == 0
        || limits.programmes > ceiling.programmes
    {
        return Err(EpgError::InvalidInput);
    }
    let wire = Rc::new(Cell::new(0_usize));
    let expanded = Rc::new(Cell::new(0_usize));
    let over = Rc::new(Cell::new(None::<LimitKind>));
    let input = MeasuredRead {
        input,
        seen: wire.clone(),
        exceeded: over.clone(),
        // Plain XML is *not* subject to the compressed-size limit.
        cap: if gzip {
            limits.compressed_bytes
        } else {
            limits.expanded_bytes
        },
        ratio: None,
        cap_kind: if gzip {
            LimitKind::Wire
        } else {
            LimitKind::Expanded
        },
    };
    let decoded: Box<dyn Read + '_> = if gzip {
        Box::new(MultiGzDecoder::new(input))
    } else {
        Box::new(input)
    };
    let expanded_reader = MeasuredRead {
        input: decoded,
        seen: expanded.clone(),
        exceeded: over.clone(),
        cap: limits.expanded_bytes,
        cap_kind: LimitKind::Expanded,
        ratio: if gzip {
            Some((wire.clone(), limits.ratio))
        } else {
            None
        },
    };
    let result = parse_xml_stream_rows(
        BufReader::new(expanded_reader),
        source_id,
        retrieved_utc,
        limits.channels,
        limits.programmes,
        cancelled,
        on_channel,
        on_programme,
        on_omitted,
        allow_c1_omission,
    );
    if let Some(reason) = over.get() {
        Err(EpgError::Capacity(reason))
    } else {
        result
    }
}

#[expect(
    clippy::too_many_arguments,
    reason = "validated row event carries separate retained and omission sinks"
)]
fn emit_stream_row<C, P, O>(
    state: &mut ParseState,
    tag: &str,
    retrieved_utc: i64,
    counts: &mut StreamedRows,
    future: &mut bool,
    on_channel: &mut C,
    on_programme: &mut P,
    on_omitted: &mut O,
) -> Result<(), EpgError>
where
    C: FnMut(GuideChannel) -> Result<(), EpgError>,
    P: FnMut(Programme, ProgrammeTruncation) -> Result<(), EpgError>,
    O: FnMut(OmittedProgrammeIdentity, ProgrammeTruncation) -> Result<(), EpgError>,
{
    match tag {
        "channel" if state.tags == ["tv"] => {
            if let Some(row) = state.channels.pop() {
                counts.channels += 1;
                on_channel(row)?;
            }
        }
        "programme" if state.tags == ["tv"] => {
            if let Some(row) = state.programmes.pop() {
                let truncated = std::mem::take(&mut state.last_programme_truncation);
                if std::mem::take(&mut state.last_programme_c1) {
                    on_omitted(
                        OmittedProgrammeIdentity {
                            source_id: row.source_id,
                            channel_id: row.channel_id,
                            start_utc: row.start_utc,
                            stop_utc: row.stop_utc,
                            title: row.title,
                        },
                        truncated,
                    )?;
                    counts.omitted_c1_programmes = counts.omitted_c1_programmes.saturating_add(1);
                } else {
                    counts.programmes += 1;
                    *future |= row.stop_utc > retrieved_utc;
                    on_programme(row, truncated)?;
                }
            }
        }
        _ => {}
    }
    Ok(())
}

/// The XMLTV format documents this header line, and common guide tools write it:
/// `<!DOCTYPE tv SYSTEM "xmltv.dtd">`. It is only recognised, never loaded. An
/// internal subset could declare entities or defaults and stays refused.
fn is_plain_doctype(declaration: &str) -> bool {
    static PLAIN: LazyLock<Regex> = LazyLock::new(|| {
        let quoted = r#"(?:"[^"<>&%\[\]]*"|'[^'<>&%\[\]]*')"#;
        Regex::new(&format!(
            r"^\s*tv(?:\s+(?:SYSTEM\s+{quoted}|PUBLIC\s+{quoted}\s+{quoted}))?\s*$"
        ))
        .expect("valid document type pattern")
    });
    declaration.len() <= 1024 && PLAIN.is_match(declaration)
}

// Keep the exact same quick-xml event, timestamp and text semantics as the
// snapshot parser. The validated-row destination and the plain header differ.
#[expect(
    clippy::too_many_arguments,
    reason = "streaming XMLTV event parser carries validation context and two row sinks"
)]
fn parse_xml_stream_rows<R, C, P, O>(
    input: R,
    source_id: &str,
    retrieved_utc: i64,
    max_channels: usize,
    max_programmes: usize,
    cancel: &AtomicBool,
    mut on_channel: C,
    mut on_programme: P,
    mut on_omitted: O,
    allow_c1_omission: bool,
) -> Result<StreamedRows, EpgError>
where
    R: BufRead,
    C: FnMut(GuideChannel) -> Result<(), EpgError>,
    P: FnMut(Programme, ProgrammeTruncation) -> Result<(), EpgError>,
    O: FnMut(OmittedProgrammeIdentity, ProgrammeTruncation) -> Result<(), EpgError>,
{
    let mut reader = Reader::from_reader(input);
    reader.config_mut().check_end_names = true;
    let mut b = Vec::new();
    let mut state = ParseState {
        max_channels,
        max_programmes,
        allow_description_truncation: true,
        allow_display_truncation: true,
        allow_c1_omission,
        ..ParseState::default()
    };
    let mut rows = StreamedRows {
        channels: 0,
        programmes: 0,
        truncated_descriptions: 0,
        truncated_titles: 0,
        truncated_subtitles: 0,
        truncated_channel_names: 0,
        conflicting_duplicate_rows: 0,
        omitted_c1_programmes: 0,
        skipped_unknown_channel: 0,
    };
    let mut seen_doctype = false;
    let mut has_future = false;
    loop {
        if cancel.load(Ordering::Relaxed) {
            return Err(EpgError::Cancelled);
        }
        let event = reader
            .read_event_into(&mut b)
            .map_err(|_| EpgError::InvalidInput)?;
        match event {
            Event::Start(tag) => state.begin(&tag, 64)?,
            Event::Empty(tag) => {
                let name = tag.name().as_ref().to_owned();
                state.begin(&tag, 64)?;
                state.end(&name, source_id)?;
                emit_stream_row(
                    &mut state,
                    &name,
                    retrieved_utc,
                    &mut rows,
                    &mut has_future,
                    &mut on_channel,
                    &mut on_programme,
                    &mut on_omitted,
                )?;
            }
            Event::End(tag) => {
                let name = tag.name().as_ref().to_owned();
                state.end(&name, source_id)?;
                emit_stream_row(
                    &mut state,
                    &name,
                    retrieved_utc,
                    &mut rows,
                    &mut has_future,
                    &mut on_channel,
                    &mut on_programme,
                    &mut on_omitted,
                )?;
            }
            Event::Text(text) => {
                // Reader 0.42 validates UTF-8 before constructing this event;
                // general references are handled independently below.
                state.add_text(text.as_ref())?;
            }
            Event::CData(text) => {
                // Reader 0.42 validates UTF-8 before constructing this event;
                // general references are handled independently below.
                state.add_text(text.as_ref())?;
            }
            Event::GeneralRef(entity) => {
                let replacement = match entity.as_ref() {
                    "amp" => '&',
                    "lt" => '<',
                    "gt" => '>',
                    "quot" => '"',
                    "apos" => '\'',
                    _ => entity
                        .resolve_char_ref()
                        .map_err(|_| EpgError::InvalidInput)?
                        .ok_or(EpgError::InvalidInput)?,
                };
                state.add_text(&replacement.to_string())?;
            }
            Event::Decl(decl) => {
                if state.seen_root {
                    return Err(EpgError::InvalidInput);
                }
                if let Some(encoding) = decl.encoding() {
                    let encoding = encoding.map_err(|_| EpgError::InvalidInput)?;
                    if !encoding.eq_ignore_ascii_case("utf-8") {
                        return Err(EpgError::InvalidInput);
                    }
                }
            }
            Event::DocType(declaration) => {
                if seen_doctype || state.seen_root || !is_plain_doctype(declaration.as_ref()) {
                    return Err(EpgError::InvalidInput);
                }
                seen_doctype = true;
            }
            Event::PI(_) => return Err(EpgError::InvalidInput),
            Event::Comment(_) => {}
            Event::Eof => break,
        }
        b.clear();
    }
    if !state.seen_root
        || !state.tags.is_empty()
        || (!allow_c1_omission && (rows.channels == 0 || rows.programmes == 0 || !has_future))
    {
        return Err(EpgError::InvalidSchedule);
    }
    rows.truncated_descriptions = state.truncated_descriptions;
    rows.truncated_titles = state.truncated_titles;
    rows.truncated_subtitles = state.truncated_subtitles;
    rows.truncated_channel_names = state.truncated_channel_names;
    Ok(rows)
}

#[cfg(test)]
mod formatted_xmltv_regression {
    use super::{
        decode_xmltv_rows, decode_xmltv_rows_omitting_c1, EpgError, LimitKind, StreamedRows,
        StreamingLimits,
    };
    use std::{fmt::Write as _, io::Cursor, sync::atomic::AtomicBool};

    #[test]
    fn quick_xml_042_escaped_identity_cdata_and_reference_compatibility() {
        let xml = "<?xml version='1.0' encoding='UTF-8'?>\
                   <tv><channel id='id&amp;\twest'><display-name>A&amp;B</display-name></channel>\
                   <programme channel='id&amp;\twest' start='20300101000000 +0000'\
                   stop='20300101010000 +0000'><title>A&#xE9;<![CDATA[&literal]]>&amp;</title>\
                   </programme></tv>";
        let mut channels = Vec::new();
        let mut programmes = Vec::new();
        let rows = decode_xmltv_rows(
            Cursor::new(xml.as_bytes()),
            "synthetic",
            0,
            false,
            StreamingLimits::candidate(),
            &AtomicBool::new(false),
            |c| {
                channels.push(c);
                Ok(())
            },
            |p, _| {
                programmes.push(p);
                Ok(())
            },
        )
        .unwrap();
        assert_eq!((rows.channels, rows.programmes), (1, 1));
        assert_eq!(channels[0].channel_id, "id&\twest");
        assert_eq!(programmes[0].channel_id, channels[0].channel_id);
        assert_eq!(programmes[0].title, "Aé&literal&");
    }

    #[test]
    fn quick_xml_042_rejects_non_utf8_and_declared_legacy_encoding() {
        let valid = b"<tv><channel id='c'><display-name>C</display-name></channel>\
                      <programme channel='c' start='20300101000000 +0000'\
                      stop='20300101010000 +0000'><title>OK</title></programme></tv>";
        let mut invalid = valid.to_vec();
        let marker = invalid.windows(2).position(|v| v == b"OK").unwrap();
        invalid[marker] = 0xff;
        for input in [
            invalid,
            [
                b"<?xml version='1.0' encoding='ISO-8859-1'?>".as_slice(),
                valid.as_slice(),
            ]
            .concat(),
        ] {
            let result = decode_xmltv_rows(
                Cursor::new(input),
                "synthetic",
                0,
                false,
                StreamingLimits::candidate(),
                &AtomicBool::new(false),
                |_| Ok(()),
                |_, _| Ok(()),
            );
            assert!(result.is_err(), "non-UTF-8 XMLTV must fail closed");
        }
    }

    /// Mirrors ordinary indented XMLTV with roughly 75,000 programmes.
    /// Previously the spaces between <programme> rows exhausted the 1 MiB
    /// text cap on the enclosing <tv> despite all fields being small.
    #[test]
    fn indented_germany_sized_guide_uses_per_field_not_root_text_budget() {
        const PROGRAMMES: usize = 75_000;
        let mut xml = String::with_capacity(18_000_000);
        xml.push_str(
            "<tv>\n                <channel id='de'><display-name>DE</display-name></channel>\n",
        );
        for i in 0..PROGRAMMES {
            writeln!(
                &mut xml,
                "                <programme channel='de' start='20300101000000 +0000' \
                 stop='20300101010000 +0000'><title>Show {i}</title></programme>"
            )
            .unwrap();
        }
        xml.push_str("</tv>");
        let cancelled = AtomicBool::new(false);
        let mut channels = 0_usize;
        let mut programmes = 0_usize;
        let stats = decode_xmltv_rows(
            Cursor::new(xml.as_bytes()),
            "synthetic",
            0,
            false,
            StreamingLimits::candidate(),
            &cancelled,
            |_| {
                channels += 1;
                Ok(())
            },
            |_, _| {
                programmes += 1;
                Ok(())
            },
        )
        .expect("normal XMLTV formatting whitespace must not trip element quota");
        assert_eq!(stats.channels, 1);
        assert_eq!(stats.programmes, PROGRAMMES);
        assert_eq!(stats.truncated_descriptions, 0);
        assert_eq!(stats.truncated_titles, 0);
        assert_eq!(stats.truncated_subtitles, 0);
        assert_eq!(stats.truncated_channel_names, 0);
        assert_eq!((channels, programmes), (1, PROGRAMMES));
    }

    #[test]
    fn display_field_boundaries_and_fragmented_entities_remain_utf8_safe() {
        for bytes in [511, 512, 513] {
            let title = "T".repeat(bytes);
            let xml = format!(
                "<tv><channel id='c'><display-name>Channel</display-name></channel>\
                 <programme channel='c' start='20300101000000 +0000'\
                 stop='20300101010000 +0000'><title>{title}</title></programme></tv>"
            );
            let mut captured = None;
            let stats = decode_xmltv_rows(
                Cursor::new(xml.as_bytes()),
                "synthetic",
                0,
                false,
                StreamingLimits::candidate(),
                &AtomicBool::new(false),
                |_| Ok(()),
                |row, flags| {
                    captured = Some((row.title, flags.title));
                    Ok(())
                },
            )
            .unwrap();
            let (stored, shortened) = captured.unwrap();
            assert_eq!(stored.len(), bytes.min(512));
            assert_eq!(shortened, bytes > 512);
            assert_eq!(stats.truncated_titles, usize::from(bytes > 512));
        }
        let xml = format!(
            "<tv><channel id='identity'><display-name>{}&amp;<![CDATA[é]]></display-name></channel>\
             <programme channel='identity' start='20300101000000 +0000'\
             stop='20300101010000 +0000'><title>{}<![CDATA[é]]>&#65;</title>\
             <sub-title>{}&#233;<![CDATA[Z]]></sub-title></programme></tv>",
            "N".repeat(511),
            "T".repeat(511),
            "S".repeat(510),
        );
        let mut channel = None;
        let mut programme = None;
        let stats = decode_xmltv_rows(
            Cursor::new(xml.as_bytes()),
            "synthetic",
            0,
            false,
            StreamingLimits::candidate(),
            &AtomicBool::new(false),
            |c| {
                channel = Some(c);
                Ok(())
            },
            |p, flags| {
                programme = Some((p, flags));
                Ok(())
            },
        )
        .unwrap();
        let channel = channel.unwrap();
        let (p, flags) = programme.unwrap();
        assert_eq!(channel.channel_id, "identity");
        assert_eq!(channel.display_name, format!("{}&", "N".repeat(511)));
        assert_eq!(p.channel_id, "identity");
        assert_eq!(p.stop_utc - p.start_utc, 3600);
        assert_eq!(p.title, "T".repeat(511));
        assert_eq!(
            p.subtitle.as_deref(),
            Some(format!("{}é", "S".repeat(510)).as_str())
        );
        assert_eq!(stats.truncated_channel_names, 1);
        assert_eq!(stats.truncated_titles, 1);
        assert_eq!(stats.truncated_subtitles, 1);
        assert!(flags.title && flags.subtitle && !flags.description);
    }

    #[test]
    fn subtitle_and_channel_name_thresholds_preserve_ids_and_utc_times() {
        for bytes in [511_usize, 512, 513] {
            let xml = format!(
                "<tv><channel id='literal.id'><display-name>{}</display-name></channel>\
                 <programme channel='literal.id' start='20300101000000 +0000'\
                 stop='20300101010000 +0000'><title>Ordinary</title>\
                 <sub-title>{}</sub-title></programme></tv>",
                "N".repeat(bytes),
                "S".repeat(bytes),
            );
            let mut channel = None;
            let mut programme = None;
            let stats = decode_xmltv_rows(
                Cursor::new(xml.as_bytes()),
                "synthetic",
                0,
                false,
                StreamingLimits::candidate(),
                &AtomicBool::new(false),
                |c| {
                    channel = Some(c);
                    Ok(())
                },
                |p, flags| {
                    programme = Some((p, flags));
                    Ok(())
                },
            )
            .unwrap();
            let c = channel.unwrap();
            let (p, flags) = programme.unwrap();
            assert_eq!(c.channel_id, "literal.id");
            assert_eq!(p.channel_id, "literal.id");
            assert_eq!(p.stop_utc - p.start_utc, 3600);
            assert_eq!(p.title, "Ordinary");
            assert_eq!(c.display_name, "N".repeat(bytes.min(512)));
            assert_eq!(
                p.subtitle.as_deref(),
                Some("S".repeat(bytes.min(512)).as_str())
            );
            assert_eq!(stats.truncated_channel_names, usize::from(bytes > 512));
            assert_eq!(stats.truncated_subtitles, usize::from(bytes > 512));
            assert_eq!(stats.truncated_titles, 0);
            assert_eq!(flags.subtitle, bytes > 512);
            assert!(!flags.title && !flags.description);
        }
    }

    #[test]
    fn valid_hex_reference_cdata_and_named_entity_cross_byte_limit_safely() {
        let xml = format!(
            "<tv><channel id='literal.id'><display-name>Normal</display-name></channel>\
             <programme channel='literal.id' start='20300101000000 +0000'\
             stop='20300101010000 +0000'>\
             <title>{}&#xE9;<![CDATA[é]]>&amp;Z</title></programme></tv>",
            "T".repeat(507),
        );
        let mut channel_id = None;
        let mut programme = None;
        let stats = decode_xmltv_rows(
            Cursor::new(xml.as_bytes()),
            "synthetic",
            0,
            false,
            StreamingLimits::candidate(),
            &AtomicBool::new(false),
            |c| {
                channel_id = Some(c.channel_id);
                Ok(())
            },
            |p, flags| {
                programme = Some((p, flags));
                Ok(())
            },
        )
        .unwrap();
        let (p, flags) = programme.unwrap();
        let expected = format!("{}éé&", "T".repeat(507));
        assert_eq!(channel_id.as_deref(), Some("literal.id"));
        assert_eq!(p.channel_id, "literal.id");
        assert_eq!(p.stop_utc - p.start_utc, 3600);
        assert_eq!(p.title, expected);
        assert_eq!(p.title.len(), 512);
        assert!(flags.title);
        assert!(!flags.subtitle && !flags.description);
        assert_eq!(stats.programmes, 1);
        assert_eq!(stats.truncated_titles, 1);
        assert_eq!(stats.truncated_channel_names, 0);
    }

    #[test]
    fn oversized_decoded_title_still_fails_after_prefix_shortening() {
        let xml = format!(
            "<tv><channel id='c'><display-name>C</display-name></channel>\
             <programme channel='c' start='20300101000000 +0000'\
             stop='20300101010000 +0000'><title>{}</title></programme></tv>",
            "T".repeat(1_048_577),
        );
        let err = decode_xmltv_rows(
            Cursor::new(xml.as_bytes()),
            "synthetic",
            0,
            false,
            StreamingLimits::candidate(),
            &AtomicBool::new(false),
            |_| Ok(()),
            |_, _| Ok(()),
        )
        .unwrap_err();
        assert_eq!(err, EpgError::Capacity(LimitKind::XmlText));
    }

    #[test]
    fn invalid_xml_entities_controls_and_doctype_stay_rejected() {
        let base = |title: &str| {
            format!(
                "<tv><channel id='c'><display-name>C</display-name></channel>\
             <programme channel='c' start='20300101000000 +0000'\
             stop='20300101010000 +0000'><title>{title}</title></programme></tv>"
            )
        };
        for xml in [
            base("A&#x1;B"),
            base("A&#xGG;B"),
            base("A&#xE9;B").replace("</tv>", "<!DOCTYPE tv></tv>"),
            base("A<![CDATA[unterminated"),
        ] {
            assert!(decode_xmltv_rows(
                Cursor::new(xml.as_bytes()),
                "synthetic",
                0,
                false,
                StreamingLimits::candidate(),
                &AtomicBool::new(false),
                |_| Ok(()),
                |_, _| Ok(()),
            )
            .is_err());
        }
    }

    #[test]
    fn oversized_description_retains_complete_schedule_and_tracks_warning() {
        let desc = format!("{}é", "x".repeat(2047));
        let xml = format!(
            "<tv><channel id='c'><display-name>Channel</display-name></channel>\
            <programme channel='c' start='20300101000000 +0000'\
            stop='20300101010000 +0000'><title>First</title>\
            <desc>{desc}<![CDATA[EXTRA]]>&amp;more</desc></programme>\
            <programme channel='c' start='20300101010000 +0000'\
            stop='20300101020000 +0000'><title>Second</title></programme></tv>"
        );
        let cancelled = AtomicBool::new(false);
        let mut descriptions = Vec::new();
        let result = decode_xmltv_rows(
            Cursor::new(xml.as_bytes()),
            "synthetic",
            0,
            false,
            StreamingLimits::candidate(),
            &cancelled,
            |_| Ok(()),
            |p, _| {
                descriptions.push(p.description);
                Ok(())
            },
        )
        .unwrap();
        assert_eq!(result.programmes, 2);
        assert_eq!(result.truncated_descriptions, 1);
        assert_eq!(descriptions[0].as_deref(), Some("x".repeat(2047).as_str()));
        assert_eq!(descriptions[1], None);
    }

    #[test]
    fn exact_utf8_description_limit_keeps_all_bytes() {
        let xml = format!(
            "<tv><channel id='c'><display-name>Channel</display-name></channel>\
            <programme channel='c' start='20300101000000 +0000'\
            stop='20300101010000 +0000'><title>Show</title><desc>{}</desc></programme></tv>",
            "é".repeat(1024),
        );
        let cancelled = AtomicBool::new(false);
        let mut descriptions = Vec::new();
        let rows = decode_xmltv_rows(
            Cursor::new(xml.as_bytes()),
            "synthetic",
            0,
            false,
            StreamingLimits::candidate(),
            &cancelled,
            |_| Ok(()),
            |p, _| {
                descriptions.push(p.description);
                Ok(())
            },
        )
        .unwrap();
        assert_eq!(rows.truncated_descriptions, 0);
        assert_eq!(descriptions[0].as_ref().unwrap().len(), 2048);
    }

    #[test]
    fn huge_description_remains_rejected_by_aggregate_text_limit() {
        let xml = format!(
            "<tv><channel id='c'><display-name>Channel</display-name></channel>\
            <programme channel='c' start='20300101000000 +0000'\
            stop='20300101010000 +0000'><title>Show</title><desc>{}</desc></programme></tv>",
            "x".repeat(1_048_577),
        );
        let cancelled = AtomicBool::new(false);
        let error = decode_xmltv_rows(
            Cursor::new(xml.as_bytes()),
            "synthetic",
            0,
            false,
            StreamingLimits::candidate(),
            &cancelled,
            |_| Ok(()),
            |_, _| Ok(()),
        )
        .unwrap_err();
        assert_eq!(error, EpgError::Capacity(LimitKind::XmlText));
    }

    #[test]
    fn oversized_actual_leaf_text_is_still_rejected() {
        let mut xml = String::from("<tv><channel id='de'><display-name>");
        xml.push_str(&"X".repeat(1_048_577));
        xml.push_str("</display-name></channel></tv>");
        let cancelled = AtomicBool::new(false);
        let outcome = decode_xmltv_rows(
            Cursor::new(xml.as_bytes()),
            "synthetic",
            0,
            false,
            StreamingLimits::candidate(),
            &cancelled,
            |_| Ok(()),
            |_, _| Ok(()),
        );
        assert_eq!(outcome.unwrap_err(), EpgError::Capacity(LimitKind::XmlText));
    }

    // Only direct programme <title>/<desc> text can be omitted for C1.
    // Parsed/ignored attributes must all obey the strict text rule.
    fn parse_with_c1_omission(input: &str) -> Result<StreamedRows, EpgError> {
        decode_xmltv_rows_omitting_c1(
            Cursor::new(input.as_bytes()),
            "synthetic",
            0,
            false,
            StreamingLimits::candidate(),
            &AtomicBool::new(false),
            |_| Ok(()),
            |_, _| Ok(()),
            |_, _| Ok(()),
        )
    }

    fn attribute_fixture() -> String {
        "<tv><channel id='c'><display-name>Channel</display-name></channel>\
         <programme channel='c' start='20300101000000 +0000'\
         stop='20300101010000 +0000'><title>Omitted</title>\
         <desc>bad&#x85;text</desc></programme>\
         <programme channel='c' start='20300101010000 +0000'\
         stop='20300101020000 +0000'><title>Retained</title></programme></tv>"
            .to_owned()
    }

    #[test]
    fn decoded_controls_in_recognized_and_ignored_attributes_are_fatal() {
        let base = attribute_fixture();
        let good = parse_with_c1_omission(&base).unwrap();
        assert_eq!((good.programmes, good.omitted_c1_programmes), (1, 1));
        for bad in [
            "&#x85;", "&#133;", "\u{0085}", "&#x1;", "&#x7F;", "\u{007f}",
        ] {
            for xml in [
                base.replacen("<tv>", &format!("<tv data-ignored='{bad}'>"), 1),
                base.replacen(
                    "<channel id='c'>",
                    &format!("<channel id='c' data-ignored='{bad}'>"),
                    1,
                ),
                base.replacen(
                    "<programme channel='c'",
                    &format!("<programme data-ignored='{bad}' channel='c'"),
                    1,
                ),
                base.replacen("<desc>", &format!("<desc data-ignored='{bad}'>"), 1),
                base.replacen(
                    "<title>Retained</title>",
                    &format!("<title data-ignored='{bad}'>Retained</title>"),
                    1,
                ),
                base.replacen("<channel id='c'>", &format!("<channel id='{bad}'>"), 1),
            ] {
                assert_eq!(
                    parse_with_c1_omission(&xml),
                    Err(EpgError::InvalidInput),
                    "unexpected acceptance of forbidden decoded attribute scalar",
                );
            }
        }
    }

    #[test]
    fn direct_title_unicode_control_omits_exactly_one_programme_across_event_kinds() {
        // Title C1 must not be silently repaired or forwarded to the row sink.
        // The same logical bad title spans text, CDATA, decimal and hex references.
        let bad = "A\u{0080}<![CDATA[\u{0093}]]>&#148;&#x9F;Z";
        let xml = format!(
            "<tv><channel id='c'><display-name>C</display-name></channel>\
             <programme channel='c' start='20300101000000 +0000'\
             stop='20300101010000 +0000'><title>{bad}</title>\
             <desc>even otherwise valid</desc></programme>\
             <programme channel='c' start='20300101010000 +0000'\
             stop='20300101020000 +0000'><title>Valid</title></programme></tv>"
        );
        let mut retained = Vec::new();
        let mut omitted = Vec::new();
        let stats = decode_xmltv_rows_omitting_c1(
            Cursor::new(xml.as_bytes()),
            "synthetic",
            0,
            false,
            StreamingLimits::candidate(),
            &AtomicBool::new(false),
            |_| Ok(()),
            |p, _| {
                retained.push(p.title);
                Ok(())
            },
            |p, _| {
                omitted.push(p.title);
                Ok(())
            },
        )
        .unwrap();
        assert_eq!((stats.programmes, stats.omitted_c1_programmes), (1, 1));
        assert_eq!(retained, ["Valid"]);
        assert_eq!(omitted.len(), 1);
        assert!(omitted[0].contains('\u{0080}'));
        // The non-transactional API must retain its strict rejection policy.
        assert_eq!(
            decode_xmltv_rows(
                Cursor::new(xml.as_bytes()),
                "synthetic",
                0,
                false,
                StreamingLimits::candidate(),
                &AtomicBool::new(false),
                |_| Ok(()),
                |_, _| Ok(())
            ),
            Err(EpgError::InvalidInput)
        );
    }

    #[test]
    fn title_unicode_control_does_not_mask_unrelated_control_or_bad_attribute() {
        let good = "<tv><channel id='c'><display-name>C</display-name></channel>\
                    <programme channel='c' start='20300101000000 +0000'\
                    stop='20300101010000 +0000'><title>Bad&#x85;</title>\
                    <desc>ordinary</desc></programme>\
                    <programme channel='c' start='20300101010000 +0000'\
                    stop='20300101020000 +0000'><title>Valid</title></programme></tv>";
        assert_eq!(
            parse_with_c1_omission(good).unwrap().omitted_c1_programmes,
            1
        );
        for invalid in [
            good.replace("<desc>ordinary", "<desc>\u{0001}ordinary"),
            good.replace("<desc>ordinary", "<desc>\u{007f}ordinary"),
            good.replace("<desc>ordinary", "<desc><nested>\u{0085}</nested>ordinary"),
            good.replace("<title>Valid", "<title ignored='&#x85;'>Valid"),
            good.replace("<display-name>C", "<display-name>\u{0085}C"),
            good.replace("</tv>", "<!DOCTYPE tv></tv>"),
        ] {
            assert_eq!(
                parse_with_c1_omission(&invalid),
                Err(EpgError::InvalidInput)
            );
        }
    }

    #[test]
    fn unicode_control_invalid_identity_is_not_silently_dropped() {
        let channels = "<channel id='known'><display-name>Known</display-name></channel>";
        let valid = "<programme channel='known' start='20300101010000 +0000' stop='20300101020000 +0000'><title>Good</title></programme>";
        let affected = "<programme channel='ghost' start='20300101000000 +0000' stop='20300101010000 +0000'><title>Bad&#x85;</title></programme>";
        for bad in [
            affected.replace("20300101000000 +0000", "INVALID"),
            affected.replace("stop='20300101010000 +0000'", "stop='INVALID'"),
            affected.replace("stop='20300101010000 +0000'", ""),
            affected.replace("20300101010000 +0000", "20290101010000 +0000"),
            affected.replace("20300101010000 +0000", "20300103010000 +0000"),
            affected.replace("Bad&#x85;", "&#x85;"),
            affected.replace(
                "<title>Bad&#x85;</title>",
                "<title/> <desc>bad&#x85;</desc>",
            ),
            affected.replace(
                "<title>Bad&#x85;</title>",
                "<title> </title><title>Bad&#x85;</title>",
            ),
        ] {
            for records in [format!("{bad}{valid}"), format!("{valid}{bad}")] {
                let source = format!("<tv>{channels}{records}</tv>");
                assert_eq!(parse_with_c1_omission(&source), Err(EpgError::InvalidInput));
            }
        }
        // No C1: the established safe incomplete-record skip remains valid.
        let incomplete = affected
            .replace("Bad&#x85;", "ordinary")
            .replace("20300101000000 +0000", "INVALID");
        let source = format!("<tv>{channels}{incomplete}{valid}</tv>");
        let counts = parse_with_c1_omission(&source).unwrap();
        assert_eq!((counts.programmes, counts.omitted_c1_programmes), (1, 0));
    }

    #[test]
    fn unicode_control_title_fragmentation_repeated_title_and_truncated_tail() {
        let channels = "<channel id='c'><display-name>C</display-name></channel>";
        let fixture = format!(
            "<tv>{channels}<programme channel='c' start='20300101000000 +0000' stop='20300101010000 +0000'><title>X&#x85;<![CDATA[Q]]>Y</title></programme><programme channel='c' start='20300101010000 +0000' stop='20300101020000 +0000'><title>First</title><title>Second&#133;</title></programme><programme channel='c' start='20300101020000 +0000' stop='20300101030000 +0000'><title>{}&#x85;</title></programme><programme channel='c' start='20300101030000 +0000' stop='20300101040000 +0000'><title>Retained</title></programme></tv>",
            "Z".repeat(512)
        );
        let mut emitted = Vec::new();
        let mut omitted = Vec::new();
        // Limit the underlying reader to one byte per read (a tiny BufReader
        // alone could bypass its buffer on large reads). This tests XMLTV
        // event assembly through split references and CDATA boundaries.
        struct OneByte<R>(R);
        impl<R: std::io::Read> std::io::Read for OneByte<R> {
            fn read(&mut self, out: &mut [u8]) -> std::io::Result<usize> {
                if out.is_empty() {
                    return Ok(0);
                }
                self.0.read(&mut out[..1])
            }
        }
        let output = decode_xmltv_rows_omitting_c1(
            std::io::BufReader::new(OneByte(Cursor::new(fixture.as_bytes()))),
            "synthetic",
            0,
            false,
            StreamingLimits::candidate(),
            &AtomicBool::new(false),
            |_| Ok(()),
            |row, _| {
                emitted.push(row.title);
                Ok(())
            },
            |row, _| {
                omitted.push(row.title);
                Ok(())
            },
        )
        .unwrap();
        assert_eq!((output.programmes, output.omitted_c1_programmes), (1, 3));
        assert_eq!(emitted, ["Retained"]);
        assert_eq!(omitted.len(), 3);
        assert!(omitted.contains(&"First".to_owned()));
        assert!(omitted.contains(&"Z".repeat(512)));
    }

    #[test]
    fn empty_self_closing_title_does_not_inflate_control_omission_count() {
        let xml = "<tv><channel id='c'><display-name>C</display-name></channel>\
                   <programme channel='c' start='20300101000000 +0000'\
                   stop='20300101010000 +0000'><title/></programme>\
                   <programme channel='c' start='20300101010000 +0000'\
                   stop='20300101020000 +0000'><title>Good</title></programme></tv>";
        let stats = parse_with_c1_omission(xml).unwrap();
        assert_eq!((stats.programmes, stats.omitted_c1_programmes), (1, 0));
    }

    #[test]
    fn allowed_attribute_whitespace_and_unicode_preserve_direct_desc_omission() {
        let base = attribute_fixture();
        for value in ["\t\n\r", "&#x9;&#xA;&#xD;", "café漢字🛰️", "&#xE9;"] {
            let xml = base.replacen("<tv>", &format!("<tv data-ignored='{value}'>"), 1);
            let stats = parse_with_c1_omission(&xml).unwrap();
            assert_eq!((stats.programmes, stats.omitted_c1_programmes), (1, 1));
        }
    }
}
