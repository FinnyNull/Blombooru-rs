//! EXIF / XMP / JSON-sidecar metadata parsing.
//!
//! Ports the Python `metadata_parsers` (gallery-dl, LoliSnatcher, EXIF/XMP)
//! behaviour into the Rust upload flow.  All parsing is best-effort: malformed
//! or oversized inputs yield empty metadata rather than errors.

use chrono::{DateTime, NaiveDate, NaiveDateTime, Utc};
use exif::{Reader as ExifReader, Value as ExifValue};
use flate2::read::ZlibDecoder;
use quick_xml::events::Event;
use quick_xml::Reader as XmlReader;
use serde_json::Value;
use std::fs;
use std::io::{BufReader, Read};
use std::path::{Path, PathBuf};

const MAX_SIDECAR_BYTES: usize = 5 * 1024 * 1024;
const MAX_CHUNK_BYTES: usize = 5 * 1024 * 1024;
const MAX_XMP_ITEMS: usize = 20_000;

/// Normalized metadata extracted from a sidecar and/or embedded image data.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ParsedMetadata {
    /// `(tag name, category)` pairs. Categories are general/artist/character/copyright/meta.
    pub tags: Vec<(String, String)>,
    /// One of `safe`, `questionable`, `explicit`.
    pub rating: Option<String>,
    pub source: Option<String>,
    pub description: Option<String>,
    pub pool_names: Vec<String>,
    pub parent_source_id: Option<String>,
    /// RFC3339 timestamp when one could be parsed.
    pub date: Option<String>,
    /// `sidecar`, `xmp`, `exif` or `none`.
    pub confidence: &'static str,
}

impl Default for ParsedMetadata {
    fn default() -> Self {
        Self {
            tags: Vec::new(),
            rating: None,
            source: None,
            description: None,
            pool_names: Vec::new(),
            parent_source_id: None,
            date: None,
            confidence: "none",
        }
    }
}

impl ParsedMetadata {
    fn with_confidence(confidence: &'static str) -> Self {
        Self {
            confidence,
            ..Self::default()
        }
    }

    fn has_data(&self) -> bool {
        !self.tags.is_empty()
            || self.rating.is_some()
            || self.source.is_some()
            || self.description.is_some()
            || !self.pool_names.is_empty()
            || self.parent_source_id.is_some()
            || self.date.is_some()
    }
}

/// Parse metadata for `media_path`, discovering sibling sidecars in this
/// precedence: `{filename}.json`, `{stem}.json`, `{filename}.xmp`, `{stem}.xmp`.
pub fn parse(media_path: &Path) -> ParsedMetadata {
    parse_with_sidecar(media_path, None)
}

/// Like [`parse`], but with an explicitly supplied sidecar (used by staging,
/// where the sidecar is uploaded as a separate multipart field).
pub fn parse_with_sidecar(media_path: &Path, sidecar: Option<&Path>) -> ParsedMetadata {
    let explicit = sidecar.map(Path::to_path_buf);
    let sidecar_path = explicit.or_else(|| discover_sidecar(media_path));
    let mut result = match sidecar_path.as_deref().and_then(read_sidecar) {
        Some((SidecarKind::Json, text)) => parse_json_text(&text),
        Some((SidecarKind::Xmp, text)) => parse_xmp_str(&text),
        None => ParsedMetadata::default(),
    };
    let sidecar_has_data = result.has_data();

    let embedded = parse_embedded(media_path);
    let embedded_has_data = embedded.has_data();
    if sidecar_has_data {
        merge_missing(&mut result, embedded);
    } else if embedded_has_data {
        result = embedded;
    } else {
        result.confidence = "none";
    }
    result
}

// ---------------------------------------------------------------------------
// Sidecar discovery / reading
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum SidecarKind {
    Json,
    Xmp,
}

fn discover_sidecar(media_path: &Path) -> Option<PathBuf> {
    let name = media_path.file_name()?.to_str()?;
    let stem = media_path.file_stem()?.to_str()?;
    let parent = media_path.parent().unwrap_or_else(|| Path::new("."));
    for candidate in [
        format!("{name}.json"),
        format!("{stem}.json"),
        format!("{name}.xmp"),
        format!("{stem}.xmp"),
    ] {
        let path = parent.join(candidate);
        if path.is_file() {
            return Some(path);
        }
    }
    None
}

fn read_sidecar(path: &Path) -> Option<(SidecarKind, String)> {
    let bytes = fs::read(path).ok()?;
    if bytes.len() > MAX_SIDECAR_BYTES {
        return None;
    }
    let text = String::from_utf8(bytes).ok()?;
    let kind = match path
        .extension()
        .and_then(|value| value.to_str())
        .map(str::to_ascii_lowercase)
        .as_deref()
    {
        Some("json") => SidecarKind::Json,
        Some("xmp") => SidecarKind::Xmp,
        _ => {
            let head = text.trim_start();
            if head.starts_with('{') {
                SidecarKind::Json
            } else if head.starts_with('<') {
                SidecarKind::Xmp
            } else {
                return None;
            }
        }
    };
    Some((kind, text))
}

// ---------------------------------------------------------------------------
// JSON sidecars (gallery-dl / LoliSnatcher shape)
// ---------------------------------------------------------------------------

fn parse_json_text(text: &str) -> ParsedMetadata {
    let mut out = ParsedMetadata::with_confidence("sidecar");
    let data: Value = match serde_json::from_str(text) {
        Ok(value) => value,
        Err(_) => return ParsedMetadata::default(),
    };
    if !data.is_object() {
        return ParsedMetadata::default();
    }
    merge_json_object(&data, &mut out);
    out
}

/// Fill `out` from a JSON object. Used for both standalone JSON sidecars and
/// JSON payloads embedded in PNG/EXIF text fields. Only empty fields are set;
/// tags are appended with category upgrades.
fn merge_json_object(data: &Value, out: &mut ParsedMetadata) {
    // Tags.
    let mut categorized = false;
    for (key, category) in [
        ("tags_general", "general"),
        ("tags_artist", "artist"),
        ("tags_character", "character"),
        ("tags_copyright", "copyright"),
        ("tags_meta", "meta"),
    ] {
        if let Some(value) = data.get(key) {
            if json_truthy(value) {
                categorized = true;
                add_json_tag_values(value, category, &mut out.tags);
            }
        }
    }
    if !categorized {
        for key in [
            "tags",
            "tagsList",
            "tag_string",
            "keywords",
            "XPKeywords",
            "dc:subject",
        ] {
            if let Some(value) = data.get(key) {
                if json_truthy(value) {
                    add_json_tag_values(value, "general", &mut out.tags);
                    break;
                }
            }
        }
    }
    for key in ["creator", "artist", "author", "byline", "photographer"] {
        if let Some(value) = data.get(key) {
            if json_truthy(value) {
                add_json_tag_values(value, "artist", &mut out.tags);
                break;
            }
        }
    }

    // Rating.
    if out.rating.is_none() {
        if let Some(raw) = first_text(data, &["rating", "xmp:Rating", "Rating", "urgency"]) {
            out.rating = normalize_rating(&raw)
                .map(str::to_owned)
                .or(Some("safe".to_owned()));
        } else {
            let url = first_text(data, &["postURL", "post_url", "url", "source"])
                .unwrap_or_default()
                .to_ascii_lowercase();
            if url.contains("safebooru") {
                out.rating = Some("safe".to_owned());
            }
        }
    }

    // Source.
    if out.source.is_none() {
        out.source = first_text(
            data,
            &[
                "source",
                "post_url",
                "postURL",
                "url",
                "sources",
                "booru_url",
                "fileURL",
                "file_url",
                "sampleURL",
                "ImageDescription",
                "identifier",
            ],
        );
        if out.source.is_none() {
            // gallery-dl can reconstruct a post URL from extractor fields.
            let category = first_text(data, &["category", "subcategory"]).unwrap_or_default();
            let id = first_text(data, &["id"]);
            if let Some(id) = id {
                let source = match category.to_ascii_lowercase().as_str() {
                    "danbooru" => Some(format!("https://danbooru.donmai.us/posts/{id}")),
                    "gelbooru" => Some(format!(
                        "https://gelbooru.com/index.php?page=post&s=view&id={id}"
                    )),
                    _ => None,
                };
                out.source = source;
            }
        }
    }

    // Description / artist commentary.
    if out.description.is_none() {
        out.description = commentary_description(data).or_else(|| {
            first_text(
                data,
                &[
                    "description",
                    "Description",
                    "notes",
                    "commentary",
                    "caption",
                    "UserComment",
                    "comment",
                ],
            )
        });
    }

    // Pools / galleries.
    if let Some(value) = data
        .get("pool")
        .or_else(|| data.get("pools"))
        .or_else(|| data.get("gallery"))
        .or_else(|| data.get("folder"))
    {
        let mut values = Vec::new();
        match value {
            Value::Array(items) => {
                for item in items {
                    if let Some(text) = value_as_text(item) {
                        values.push(text);
                    } else if item.is_object() {
                        if let Some(name) = first_text(item, &["name", "title"]) {
                            values.push(name);
                        }
                    }
                }
            }
            Value::Object(_) => {
                if let Some(name) = first_text(value, &["name", "title"]) {
                    values.push(name);
                }
            }
            _ => {
                if let Some(text) = value_as_text(value) {
                    values.push(text);
                }
            }
        }
        for name in values {
            if !out.pool_names.iter().any(|existing| existing == &name) {
                out.pool_names.push(name);
            }
        }
    }

    // Parent id and date.
    if out.parent_source_id.is_none() {
        out.parent_source_id = first_text(data, &["parent_id", "parentId"])
            .map(|value| value.to_string())
            .filter(|value| !value.is_empty());
    }
    if out.date.is_none() {
        if let Some(raw) = first_text(
            data,
            &[
                "date",
                "created_at",
                "upload_date",
                "uploaded_at",
                "timestamp",
                "datetime",
                "postDate",
                "creation_time",
                "creationtime",
            ],
        ) {
            out.date = normalize_date(&raw);
        }
    }
}

fn json_truthy(value: &Value) -> bool {
    match value {
        Value::Null => false,
        Value::Bool(flag) => *flag,
        Value::String(text) => !text.trim().is_empty(),
        Value::Array(items) => !items.is_empty(),
        Value::Object(map) => !map.is_empty(),
        Value::Number(_) => true,
    }
}

fn value_as_text(value: &Value) -> Option<String> {
    match value {
        Value::String(text) => {
            let text = unescape_html(text.trim());
            if text.is_empty() {
                None
            } else {
                Some(text)
            }
        }
        Value::Number(number) => Some(number.to_string()),
        Value::Bool(flag) => Some(flag.to_string()),
        Value::Array(items) => items.first().and_then(value_as_text),
        Value::Object(_) | Value::Null => None,
    }
}

fn first_text(value: &Value, keys: &[&str]) -> Option<String> {
    for key in keys {
        if let Some(found) = value.get(*key).and_then(value_as_text) {
            return Some(found);
        }
    }
    None
}

fn add_json_tag_values(value: &Value, default_category: &str, out: &mut Vec<(String, String)>) {
    match value {
        Value::Array(items) => {
            for item in items {
                if item.is_object() {
                    if let Some(name) = first_text(
                        item,
                        &["fullString", "name", "tag", "string", "value", "title"],
                    ) {
                        let category = first_text(item, &["tagType", "category", "type"])
                            .map(|raw| clean_category(&raw))
                            .unwrap_or(default_category);
                        // Array entries are individual tags, so keep their
                        // spaces (normalized to underscores by push_tag).
                        push_tag(out, &name, category);
                    }
                } else if let Some(text) = value_as_text(item) {
                    push_tag(out, &text, default_category);
                }
            }
        }
        Value::Object(_) => {
            if let Some(name) = first_text(value, &["fullString", "name", "tag", "string"]) {
                let category = first_text(value, &["tagType", "category", "type"])
                    .map(|raw| clean_category(&raw))
                    .unwrap_or(default_category);
                push_tag(out, &name, category);
            }
        }
        _ => {
            if let Some(text) = value_as_text(value) {
                for part in split_tag_string(&text) {
                    push_tag(out, part, default_category);
                }
            }
        }
    }
}

fn commentary_description(data: &Value) -> Option<String> {
    let commentary = data.get("artist_commentary")?;
    if let Value::Object(_) = commentary {
        let title = first_text(commentary, &["translated_title", "original_title"]);
        let translated = first_text(commentary, &["translated_description"]);
        let original = first_text(commentary, &["original_description"]);
        let mut parts = Vec::new();
        if let Some(title) = title {
            parts.push(title);
        }
        if let Some(description) = translated {
            parts.push(description.clone());
            if let Some(original) = original {
                if original != description {
                    parts.push(original);
                }
            }
        } else if let Some(original) = original {
            parts.push(original);
        }
        if parts.is_empty() {
            None
        } else {
            Some(parts.join("\n\n"))
        }
    } else {
        value_as_text(commentary)
    }
}

// ---------------------------------------------------------------------------
// XMP (sidecar and embedded)
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, Copy)]
enum XmpKind {
    Tags(&'static str),
    Rating,
    Source,
    Description,
    Date,
}

fn xmp_kind(name: &str) -> Option<XmpKind> {
    match name.to_ascii_lowercase().as_str() {
        "subject" | "tags" | "keywords" | "lastkeyw" | "hierarchicalsubject" | "cataloguesets" => {
            Some(XmpKind::Tags("general"))
        }
        "creator" | "author" | "artist" | "byline" | "photographer" => {
            Some(XmpKind::Tags("artist"))
        }
        "character" | "characters" | "personinimage" | "persons" => {
            Some(XmpKind::Tags("character"))
        }
        "copyright" | "series" => Some(XmpKind::Tags("copyright")),
        "rating" | "urgency" => Some(XmpKind::Rating),
        "source" | "url" | "identifier" | "webstatement" => Some(XmpKind::Source),
        "description" | "comment" | "usercomment" | "caption" | "imagedescription" => {
            Some(XmpKind::Description)
        }
        "date" | "createdate" | "modifydate" | "datecreated" | "creation_time" | "creationtime"
        | "postdate" | "metadatadate" => Some(XmpKind::Date),
        _ => None,
    }
}

fn local_name(name: &str) -> String {
    match name.rsplit_once('}') {
        Some((_, local)) => local.to_owned(),
        None => match name.rsplit_once(':') {
            Some((_, local)) => local.to_owned(),
            None => name.to_owned(),
        },
    }
}

fn parse_xmp_str(content: &str) -> ParsedMetadata {
    let mut out = ParsedMetadata::with_confidence("xmp");
    let mut reader = XmlReader::from_str(content);
    // Tolerate snippets and self-closing tags, and never expand DTD or
    // external entities: only the five predefined XML entities are used.
    reader.config_mut().trim_text(true);
    reader.config_mut().expand_empty_elements = true;
    reader.config_mut().check_end_names = false;
    reader.config_mut().allow_unmatched_ends = true;

    let mut stack: Vec<(String, Option<XmpKind>)> = Vec::new();
    let mut texts: Vec<String> = Vec::new();
    let mut items = 0usize;

    loop {
        if items >= MAX_XMP_ITEMS {
            break;
        }
        let event = match reader.read_event() {
            Ok(event) => event,
            Err(_) => break,
        };
        match event {
            Event::Start(start) => {
                let name = local_name(start.name().as_ref());
                let kind = xmp_kind(&name);
                for attribute in start.attributes().flatten() {
                    let attr_name = local_name(attribute.key.as_ref());
                    if let Some(kind) = xmp_kind(&attr_name) {
                        let value = unescape_html(attribute.value.as_ref());
                        apply_xmp_kind(&mut out, kind, &value, &mut items);
                    }
                }
                stack.push((name, kind));
                texts.push(String::new());
            }
            Event::Empty(empty) => {
                for attribute in empty.attributes().flatten() {
                    let attr_name = local_name(attribute.key.as_ref());
                    if let Some(kind) = xmp_kind(&attr_name) {
                        let value = unescape_html(attribute.value.as_ref());
                        apply_xmp_kind(&mut out, kind, &value, &mut items);
                    }
                }
            }
            Event::Text(text) => {
                if let Some(current) = texts.last_mut() {
                    current.push_str(text.as_ref());
                }
            }
            Event::CData(text) => {
                if let Some(current) = texts.last_mut() {
                    current.push_str(text.as_ref());
                }
            }
            Event::End(_) => {
                let (name, own_kind) = stack.pop().unwrap_or_default();
                let raw = texts.pop().unwrap_or_default();
                let value = unescape_html(raw.trim());
                // rdf:li values inherit the kind of their container and each
                // one is a single tag (spaces become underscores).
                let is_item = name.eq_ignore_ascii_case("li");
                let kind = if is_item {
                    stack.iter().rev().find_map(|(_, kind)| *kind)
                } else {
                    own_kind
                };
                if let Some(kind) = kind {
                    if !value.is_empty() {
                        if is_item {
                            if let XmpKind::Tags(category) = kind {
                                if items < MAX_XMP_ITEMS {
                                    items += 1;
                                    push_tag(&mut out.tags, &value, category);
                                }
                            } else {
                                apply_xmp_kind(&mut out, kind, &value, &mut items);
                            }
                        } else {
                            apply_xmp_kind(&mut out, kind, &value, &mut items);
                        }
                    }
                }
            }
            Event::Eof => break,
            // General entity references are never expanded (no DTD resolution).
            Event::DocType(_)
            | Event::Comment(_)
            | Event::PI(_)
            | Event::Decl(_)
            | Event::GeneralRef(_) => {}
        }
    }
    out.tags.truncate(MAX_XMP_ITEMS);
    out
}

fn apply_xmp_kind(out: &mut ParsedMetadata, kind: XmpKind, value: &str, items: &mut usize) {
    match kind {
        XmpKind::Tags(category) => {
            for part in split_tag_string(value) {
                if *items >= MAX_XMP_ITEMS {
                    break;
                }
                *items += 1;
                push_tag(&mut out.tags, part, category);
            }
        }
        XmpKind::Rating => {
            if out.rating.is_none() {
                out.rating = normalize_rating(value).map(str::to_owned);
                *items += 1;
            }
        }
        XmpKind::Source => {
            if out.source.is_none() && !value.trim().is_empty() {
                out.source = Some(value.trim().to_owned());
                *items += 1;
            }
        }
        XmpKind::Description => {
            if out.description.is_none() && !value.trim().is_empty() {
                out.description = Some(value.trim().to_owned());
                *items += 1;
            }
        }
        XmpKind::Date => {
            if out.date.is_none() {
                out.date = normalize_date(value);
                *items += 1;
            }
        }
    }
}

// ---------------------------------------------------------------------------
// Embedded PNG text chunks
// ---------------------------------------------------------------------------

fn parse_png_text(path: &Path) -> ParsedMetadata {
    let mut out = ParsedMetadata::default();
    let mut file = match fs::File::open(path) {
        Ok(file) => file,
        Err(_) => return out,
    };
    let mut signature = [0u8; 8];
    if file.read_exact(&mut signature).is_err() || signature != *b"\x89PNG\r\n\x1a\n" {
        return out;
    }
    let mut bytes = signature.to_vec();
    if file.take(64 * 1024 * 1024).read_to_end(&mut bytes).is_err() {
        return out;
    }
    let mut offset = 8usize;
    while offset + 8 <= bytes.len() {
        let length = u32::from_be_bytes([
            bytes[offset],
            bytes[offset + 1],
            bytes[offset + 2],
            bytes[offset + 3],
        ]) as usize;
        let kind = &bytes[offset + 4..offset + 8];
        offset += 8;
        if length > MAX_CHUNK_BYTES || offset + length > bytes.len() {
            break;
        }
        let data = &bytes[offset..offset + length];
        offset += length + 4; // skip CRC
        if offset > bytes.len() {
            break;
        }
        match kind {
            b"tEXt" => {
                if let Some((keyword, value)) = split_text_chunk(data) {
                    let value = String::from_utf8_lossy(value);
                    apply_text_chunk(&mut out, &keyword, &value);
                }
            }
            b"zTXt" => {
                if let Some((keyword, compressed)) = split_text_chunk(data) {
                    if compressed.first() == Some(&0) {
                        if let Some(value) = inflate(&compressed[1..]) {
                            apply_text_chunk(&mut out, &keyword, &value);
                        }
                    }
                }
            }
            b"iTXt" => {
                if let Some((keyword, rest)) = split_text_chunk(data) {
                    if let Some(value) = decode_itxt(rest) {
                        apply_text_chunk(&mut out, &keyword, &value);
                    }
                }
            }
            b"IEND" => break,
            _ => {}
        }
    }
    if out.has_data() {
        out.confidence = "exif";
    }
    out
}

/// Combine PNG text chunks, embedded XMP and EXIF fields from the media file.
fn parse_embedded(path: &Path) -> ParsedMetadata {
    let mut out = parse_png_text(path);
    let exif = parse_exif(path);
    let exif_has_data = exif.has_data();
    merge_missing(&mut out, exif);
    if !out.has_data() {
        out.confidence = "none";
    } else if out.confidence == "none" && exif_has_data {
        out.confidence = "exif";
    }
    out
}

fn split_text_chunk(data: &[u8]) -> Option<(String, &[u8])> {
    let nul = data.iter().position(|byte| *byte == 0)?;
    let keyword = String::from_utf8_lossy(&data[..nul]).into_owned();
    Some((keyword, &data[nul + 1..]))
}

fn inflate(data: &[u8]) -> Option<String> {
    let mut decoder = ZlibDecoder::new(data);
    let mut output = Vec::new();
    decoder
        .by_ref()
        .take(MAX_CHUNK_BYTES as u64)
        .read_to_end(&mut output)
        .ok()?;
    Some(String::from_utf8_lossy(&output).into_owned())
}

fn decode_itxt(rest: &[u8]) -> Option<String> {
    if rest.len() < 2 {
        return None;
    }
    let flag = rest[0];
    let method = rest[1];
    let mut pos = 2;
    // language tag, then translated keyword
    for _ in 0..2 {
        let end = rest.get(pos..)?.iter().position(|byte| *byte == 0)? + pos;
        pos = end + 1;
    }
    let payload = rest.get(pos..)?;
    if flag == 1 && method == 0 {
        inflate(payload)
    } else {
        Some(String::from_utf8_lossy(payload).into_owned())
    }
}

fn apply_text_chunk(out: &mut ParsedMetadata, keyword: &str, value: &str) {
    let key = keyword.trim().to_ascii_lowercase();
    if matches!(key.as_str(), "xmp" | "xml:com.adobe.xmp") {
        let parsed = parse_xmp_str(value);
        if parsed.has_data() {
            merge_missing(out, parsed);
            out.confidence = "xmp";
        }
        return;
    }
    let trimmed = value.trim();
    if trimmed.starts_with('{') {
        if let Ok(data) = serde_json::from_str::<Value>(trimmed) {
            if data.is_object() {
                merge_json_object(&data, out);
            }
        }
        return;
    }
    if trimmed.is_empty() {
        return;
    }
    match key.as_str() {
        "keywords" => {
            for part in split_tag_string(trimmed) {
                push_tag(&mut out.tags, part, "general");
            }
        }
        "author" | "artist" | "creator" => {
            for part in split_tag_string(trimmed) {
                push_tag(&mut out.tags, part, "artist");
            }
        }
        "source" | "url" => {
            if out.source.is_none() {
                out.source = Some(unescape_html(trimmed));
            }
        }
        "parameters" => {
            // A1111-style: keep the prompt text, skip the generation settings.
            if out.description.is_none() {
                let prompt = trimmed
                    .split("Negative prompt:")
                    .next()
                    .unwrap_or(trimmed)
                    .trim();
                if !prompt.is_empty() {
                    out.description = Some(prompt.to_owned());
                }
            }
        }
        "prompt" | "workflow" | "comment" | "description" | "title"
            if out.description.is_none() =>
        {
            out.description = Some(unescape_html(trimmed));
        }
        _ => {}
    }
}

// ---------------------------------------------------------------------------
// EXIF
// ---------------------------------------------------------------------------

fn parse_exif(path: &Path) -> ParsedMetadata {
    let mut out = ParsedMetadata::default();
    let file = match fs::File::open(path) {
        Ok(file) => file,
        Err(_) => return out,
    };
    let mut reader = BufReader::new(file);
    let exif = match ExifReader::new().read_from_container(&mut reader) {
        Ok(exif) => exif,
        Err(_) => return out,
    };
    for field in exif.fields() {
        match field.tag.number() {
            0x9286 => {
                // UserComment
                if let Some(bytes) = exif_bytes(&field.value) {
                    if let Some(text) = decode_user_comment(&bytes) {
                        if text.trim_start().starts_with('{') {
                            if let Ok(data) = serde_json::from_str::<Value>(text.trim()) {
                                if data.is_object() {
                                    merge_json_object(&data, &mut out);
                                }
                            }
                        } else if out.description.is_none() && !text.trim().is_empty() {
                            out.description = Some(text.trim().to_owned());
                        }
                    }
                }
            }
            0x010E => {
                // ImageDescription
                if let Some(text) = exif_ascii(&field.value) {
                    if text.trim_start().starts_with('{') {
                        if let Ok(data) = serde_json::from_str::<Value>(text.trim()) {
                            if data.is_object() {
                                merge_json_object(&data, &mut out);
                            }
                        }
                    } else if out.description.is_none() && !text.trim().is_empty() {
                        out.description = Some(text.trim().to_owned());
                    }
                }
            }
            0x013B => {
                // Artist
                if let Some(text) = exif_ascii(&field.value) {
                    for part in split_tag_string(&text) {
                        push_tag(&mut out.tags, part, "artist");
                    }
                }
            }
            0x9C9E => {
                // XPKeywords (UTF-16LE, semicolon/comma separated)
                if let Some(bytes) = exif_bytes(&field.value) {
                    let text = decode_utf16le(&bytes);
                    for part in split_tag_string(&text) {
                        push_tag(&mut out.tags, part, "general");
                    }
                }
            }
            0x4746 => {
                // Rating (0-5)
                if out.rating.is_none() {
                    if let Some(number) = field.value.get_uint(0) {
                        out.rating = normalize_rating(&number.to_string()).map(str::to_owned);
                    } else if let Some(text) = exif_ascii(&field.value) {
                        out.rating = normalize_rating(&text).map(str::to_owned);
                    }
                }
            }
            0x9003 => {
                // DateTimeOriginal
                if out.date.is_none() {
                    if let Some(text) = exif_ascii(&field.value) {
                        out.date = normalize_date(&text);
                    }
                }
            }
            _ => {}
        }
    }
    if out.has_data() {
        out.confidence = "exif";
    }
    out
}

fn exif_bytes(value: &ExifValue) -> Option<Vec<u8>> {
    match value {
        ExifValue::Undefined(bytes, _) | ExifValue::Byte(bytes) => Some(bytes.clone()),
        ExifValue::Ascii(parts) => parts.first().cloned(),
        _ => None,
    }
}

fn exif_ascii(value: &ExifValue) -> Option<String> {
    match value {
        ExifValue::Ascii(parts) => parts.first().map(|bytes| {
            String::from_utf8_lossy(bytes)
                .replace('\0', "")
                .trim()
                .to_owned()
        }),
        ExifValue::Byte(bytes) | ExifValue::Undefined(bytes, _) => {
            let text = String::from_utf8_lossy(bytes).replace('\0', "");
            if text.trim().is_empty() {
                None
            } else {
                Some(text.trim().to_owned())
            }
        }
        _ => value.get_uint(0).map(|number| number.to_string()),
    }
}

/// Decode the 8-byte-prefixed EXIF UserComment payload.
fn decode_user_comment(raw: &[u8]) -> Option<String> {
    if raw.is_empty() {
        return None;
    }
    if raw.len() >= 8 {
        let prefix = &raw[..8];
        let payload = &raw[8..];
        if prefix.starts_with(b"UNICODE") {
            if payload.starts_with(&[0xff, 0xfe]) {
                let text = decode_utf16le(&payload[2..]);
                if !text.is_empty() {
                    return Some(text);
                }
            }
            if payload.starts_with(&[0xfe, 0xff]) {
                let text = decode_utf16be(&payload[2..]);
                if !text.is_empty() {
                    return Some(text);
                }
            }
            if payload.len() >= 2 && payload[1] == 0 && payload[0] != 0 {
                let text = decode_utf16le(payload);
                if !text.is_empty() {
                    return Some(text);
                }
            }
            if payload.len() >= 2 && payload[0] == 0 && payload[1] != 0 {
                let text = decode_utf16be(payload);
                if !text.is_empty() {
                    return Some(text);
                }
            }
            for text in [
                decode_utf16le(payload),
                decode_utf16be(payload),
                decode_latin1(payload),
            ] {
                if !text.is_empty() {
                    return Some(text);
                }
            }
        } else if prefix.starts_with(b"ASCII") {
            let text = String::from_utf8_lossy(payload)
                .replace('\0', "")
                .trim()
                .to_owned();
            if !text.is_empty() {
                return Some(text);
            }
            let text = decode_latin1(payload);
            if !text.is_empty() {
                return Some(text);
            }
        } else if prefix.iter().all(|byte| *byte == 0) {
            for text in [
                String::from_utf8_lossy(payload)
                    .replace('\0', "")
                    .trim()
                    .to_owned(),
                decode_utf16le(payload),
                decode_latin1(payload),
            ] {
                if !text.is_empty() {
                    return Some(text);
                }
            }
        }
    }
    let text = String::from_utf8_lossy(raw)
        .replace('\0', "")
        .trim()
        .to_owned();
    if !text.is_empty() {
        return Some(text);
    }
    let text = decode_utf16le(raw);
    if !text.is_empty() {
        return Some(text);
    }
    let text = decode_latin1(raw);
    if text.is_empty() {
        None
    } else {
        Some(text)
    }
}

fn decode_utf16le(bytes: &[u8]) -> String {
    let (chunks, _) = bytes.as_chunks::<2>();
    let units: Vec<u16> = chunks
        .iter()
        .map(|pair| u16::from_le_bytes(*pair))
        .collect();
    String::from_utf16_lossy(&units)
        .replace('\0', "")
        .trim()
        .to_owned()
}

fn decode_utf16be(bytes: &[u8]) -> String {
    let (chunks, _) = bytes.as_chunks::<2>();
    let units: Vec<u16> = chunks
        .iter()
        .map(|pair| u16::from_be_bytes(*pair))
        .collect();
    String::from_utf16_lossy(&units)
        .replace('\0', "")
        .trim()
        .to_owned()
}

fn decode_latin1(bytes: &[u8]) -> String {
    bytes
        .iter()
        .map(|byte| char::from(*byte))
        .collect::<String>()
        .replace('\0', "")
        .trim()
        .to_owned()
}

// ---------------------------------------------------------------------------
// Normalization helpers
// ---------------------------------------------------------------------------

fn merge_missing(dst: &mut ParsedMetadata, src: ParsedMetadata) {
    for (name, category) in src.tags {
        push_tag(&mut dst.tags, &name, &category);
    }
    if dst.rating.is_none() {
        dst.rating = src.rating;
    }
    if dst.source.is_none() {
        dst.source = src.source;
    }
    if dst.description.is_none() {
        dst.description = src.description;
    }
    if dst.date.is_none() {
        dst.date = src.date;
    }
    if dst.parent_source_id.is_none() {
        dst.parent_source_id = src.parent_source_id;
    }
    for pool in src.pool_names {
        if !dst.pool_names.contains(&pool) {
            dst.pool_names.push(pool);
        }
    }
}

fn clean_category(raw: &str) -> &'static str {
    match raw.trim().to_ascii_lowercase().as_str() {
        "artist" => "artist",
        "character" => "character",
        "copyright" => "copyright",
        "meta" => "meta",
        _ => "general",
    }
}

fn split_tag_string(value: &str) -> Vec<&str> {
    let value = value.trim();
    if value.is_empty() {
        return Vec::new();
    }
    if value.contains(';') {
        value.split(';').collect()
    } else if value.contains('\n') {
        value.split('\n').collect()
    } else if value.contains(',') {
        value.split(',').collect()
    } else {
        value.split_whitespace().collect()
    }
}

fn push_tag(tags: &mut Vec<(String, String)>, name: &str, category: &str) {
    let name = name.trim().trim_start_matches('#').trim();
    if name.is_empty() || tags.len() >= MAX_XMP_ITEMS {
        return;
    }
    let name = unescape_html(name).replace(char::is_whitespace, "_");
    let name = name.trim_matches('_').to_ascii_lowercase();
    if name.is_empty() {
        return;
    }
    let category = clean_category(category);
    if let Some(existing) = tags.iter_mut().find(|(existing, _)| existing == &name) {
        // A later, more specific category upgrades a previously general tag.
        if existing.1 == "general" && category != "general" {
            existing.1 = category.to_owned();
        }
    } else {
        tags.push((name, category.to_owned()));
    }
}

/// Map gallery-dl / booru rating values to the three supported values.
fn normalize_rating(raw: &str) -> Option<&'static str> {
    match raw.trim().to_ascii_lowercase().as_str() {
        "g" | "s" | "general" | "safe" | "sensitive" | "0" | "1" | "2" => Some("safe"),
        "q" | "questionable" | "3" => Some("questionable"),
        "e" | "explicit" | "4" | "5" => Some("explicit"),
        _ => None,
    }
}

fn normalize_date(raw: &str) -> Option<String> {
    let value = unescape_html(raw.trim());
    let value = value.trim();
    if value.is_empty() {
        return None;
    }
    if let Ok(date) = DateTime::parse_from_rfc3339(value) {
        return Some(date.to_rfc3339());
    }
    if let Ok(timestamp) = value.parse::<i64>() {
        let (mut seconds, mut nanos) = match timestamp.abs() {
            magnitude if magnitude >= 10_000_000_000_000 => {
                (timestamp / 1_000_000, (timestamp % 1_000_000) * 1_000)
            }
            magnitude if magnitude >= 10_000_000_000 => {
                (timestamp / 1_000, (timestamp % 1_000) * 1_000_000)
            }
            _ => (timestamp, 0),
        };
        if nanos < 0 {
            seconds -= 1;
            nanos += 1_000_000_000;
        }
        if let Some(date) = DateTime::<Utc>::from_timestamp(seconds, nanos as u32) {
            return Some(date.to_rfc3339());
        }
    }
    for format in [
        "%Y-%m-%dT%H:%M:%S%.f",
        "%Y-%m-%d %H:%M:%S%.f",
        "%Y-%m-%dT%H:%M:%S",
        "%Y-%m-%d %H:%M:%S",
        "%Y/%m/%d %H:%M:%S",
        "%Y:%m:%d %H:%M:%S",
        "%Y-%m-%dT%H:%M",
        "%Y%m%d_%H%M%S",
        "%Y%m%d%H%M%S",
        "%a %b %d %H:%M:%S %Y",
        "%A %B %d %H:%M:%S %Y",
        "%b %d %Y",
    ] {
        if let Ok(naive) = NaiveDateTime::parse_from_str(value, format) {
            return Some(DateTime::<Utc>::from_naive_utc_and_offset(naive, Utc).to_rfc3339());
        }
    }
    for format in ["%Y-%m-%d", "%Y/%m/%d", "%Y%m%d"] {
        if let Ok(date) = NaiveDate::parse_from_str(value, format) {
            if let Some(naive) = date.and_hms_opt(0, 0, 0) {
                return Some(DateTime::<Utc>::from_naive_utc_and_offset(naive, Utc).to_rfc3339());
            }
        }
    }
    None
}

fn unescape_html(input: &str) -> String {
    if !input.contains('&') {
        return input.to_owned();
    }
    let mut out = String::with_capacity(input.len());
    let mut rest = input;
    while let Some(position) = rest.find('&') {
        out.push_str(&rest[..position]);
        let tail = &rest[position + 1..];
        if let Some(end) = tail.find(';') {
            let entity = &tail[..end];
            let decoded = match entity {
                "amp" => Some('&'),
                "lt" => Some('<'),
                "gt" => Some('>'),
                "quot" => Some('"'),
                "apos" | "#39" | "#x27" | "#X27" => Some('\''),
                "nbsp" | "#160" | "#xa0" | "#XA0" => Some('\u{a0}'),
                _ => {
                    if let Some(hex) = entity
                        .strip_prefix("#x")
                        .or_else(|| entity.strip_prefix("#X"))
                    {
                        u32::from_str_radix(hex, 16).ok().and_then(char::from_u32)
                    } else if let Some(decimal) = entity.strip_prefix('#') {
                        decimal.parse::<u32>().ok().and_then(char::from_u32)
                    } else {
                        None
                    }
                }
            };
            if let Some(decoded) = decoded {
                out.push(decoded);
                rest = &tail[end + 1..];
                continue;
            }
        }
        out.push('&');
        rest = tail;
    }
    out.push_str(rest);
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::PathBuf;
    use uuid::Uuid;

    struct TempDir {
        path: PathBuf,
    }

    impl TempDir {
        fn new() -> Self {
            let path = std::env::temp_dir().join(format!("blombooru-metadata-{}", Uuid::new_v4()));
            fs::create_dir_all(&path).expect("create temp dir");
            Self { path }
        }
    }

    impl Drop for TempDir {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.path);
        }
    }

    #[test]
    fn gallery_dl_json_sidecar() {
        let dir = TempDir::new();
        let media = dir.path.join("a.png");
        fs::write(&media, b"not really a png").unwrap();
        let sidecar = r#"{
            "category": "danbooru",
            "tags_general": ["blue eyes", "smile"],
            "tags_artist": ["some artist"],
            "rating": "sensitive",
            "post_url": "https://example.com/post/1",
            "description": "A &amp; B",
            "pool": [{"name": "Series One"}],
            "parent_id": 42,
            "date": "2024-01-02T03:04:05+00:00"
        }"#;
        fs::write(dir.path.join("a.png.json"), sidecar).unwrap();

        let parsed = parse(&media);
        assert_eq!(parsed.confidence, "sidecar");
        assert!(parsed
            .tags
            .contains(&("blue_eyes".into(), "general".into())));
        assert!(parsed.tags.contains(&("smile".into(), "general".into())));
        assert!(parsed
            .tags
            .contains(&("some_artist".into(), "artist".into())));
        assert_eq!(parsed.rating.as_deref(), Some("safe"));
        assert_eq!(parsed.source.as_deref(), Some("https://example.com/post/1"));
        assert_eq!(parsed.description.as_deref(), Some("A & B"));
        assert_eq!(parsed.pool_names, vec!["Series One".to_owned()]);
        assert_eq!(parsed.parent_source_id.as_deref(), Some("42"));
        assert_eq!(parsed.date.as_deref(), Some("2024-01-02T03:04:05+00:00"));
    }

    #[test]
    fn lolisnatcher_json_sidecar() {
        let dir = TempDir::new();
        let media = dir.path.join("b.png");
        fs::write(&media, b"not really a png").unwrap();
        let sidecar = r#"{
            "isSnatched": true,
            "postURL": "https://safebooru.org/index.php?page=post&s=view&id=7",
            "tagsList": [
                {"fullString": "blue_eyes", "tagType": "general"},
                {"name": "artist name", "category": "artist"},
                "smile"
            ],
            "booru": "safebooru",
            "postDate": "2024-03-04 05:06:07"
        }"#;
        fs::write(dir.path.join("b.json"), sidecar).unwrap();

        let parsed = parse(&media);
        assert_eq!(parsed.confidence, "sidecar");
        assert_eq!(parsed.rating.as_deref(), Some("safe"));
        assert!(parsed
            .tags
            .contains(&("blue_eyes".into(), "general".into())));
        assert!(parsed
            .tags
            .contains(&("artist_name".into(), "artist".into())));
        assert!(parsed.tags.contains(&("smile".into(), "general".into())));
        assert!(parsed.source.as_deref().unwrap().contains("safebooru.org"));
        assert_eq!(parsed.date.as_deref(), Some("2024-03-04T05:06:07+00:00"));
    }

    #[test]
    fn xmp_string_parse() {
        let xmp = r#"<?xpacket begin="?" id="W5M0MpCehiHzreSzNTczkc9d"?>
        <x:xmpmeta xmlns:x="adobe:ns:meta/" xmlns:rdf="http://www.w3.org/1999/02/22-rdf-syntax-ns#"
                   xmlns:dc="http://purl.org/dc/elements/1.1/" xmlns:xmp="http://ns.adobe.com/xap/1.0/"
                   xmlns:pdf="http://ns.adobe.com/pdf/1.3/">
          <rdf:RDF>
            <rdf:Description rdf:about=""
                xmp:Rating="3" dc:source="https://example.org/art/9"
                dc:description="A description">
              <dc:subject><rdf:Bag><rdf:li>blue eyes</rdf:li><rdf:li>smile</rdf:li></rdf:Bag></dc:subject>
              <dc:creator><rdf:Seq><rdf:li>some artist</rdf:li></rdf:Seq></dc:creator>
              <pdf:Keywords>red hair, long hair</pdf:Keywords>
              <xmp:CreateDate>2024-05-06T07:08:09Z</xmp:CreateDate>
            </rdf:Description>
          </rdf:RDF>
        </x:xmpmeta>"#;
        let parsed = parse_xmp_str(xmp);
        assert_eq!(parsed.confidence, "xmp");
        assert!(parsed
            .tags
            .contains(&("blue_eyes".into(), "general".into())));
        assert!(parsed.tags.contains(&("smile".into(), "general".into())));
        assert!(parsed
            .tags
            .contains(&("some_artist".into(), "artist".into())));
        assert!(parsed.tags.contains(&("red_hair".into(), "general".into())));
        assert_eq!(parsed.rating.as_deref(), Some("questionable"));
        assert_eq!(parsed.source.as_deref(), Some("https://example.org/art/9"));
        assert_eq!(parsed.description.as_deref(), Some("A description"));
        assert_eq!(parsed.date.as_deref(), Some("2024-05-06T07:08:09+00:00"));
    }

    #[test]
    fn png_text_chunk() {
        let dir = TempDir::new();
        let media = dir.path.join("text.png");
        let mut bytes = b"\x89PNG\r\n\x1a\n".to_vec();
        let mut png_chunk = |kind: &[u8; 4], data: &[u8]| {
            bytes.extend_from_slice(&(data.len() as u32).to_be_bytes());
            bytes.extend_from_slice(kind);
            bytes.extend_from_slice(data);
            bytes.extend_from_slice(&[0u8; 4]);
        };
        png_chunk(b"IHDR", &[0u8; 13]);
        png_chunk(b"tEXt", b"Keywords\0blue eyes; smile");
        png_chunk(b"tEXt", b"Comment\0hello world");
        png_chunk(b"IEND", b"");
        fs::write(&media, bytes).unwrap();

        let parsed = parse(&media);
        assert_eq!(parsed.confidence, "exif");
        assert!(parsed
            .tags
            .contains(&("blue_eyes".into(), "general".into())));
        assert!(parsed.tags.contains(&("smile".into(), "general".into())));
        assert_eq!(parsed.description.as_deref(), Some("hello world"));
    }

    #[test]
    fn png_text_chunks_survive_idat() {
        let dir = TempDir::new();
        let media = dir.path.join("embedded.png");
        let mut bytes = b"\x89PNG\r\n\x1a\n".to_vec();
        let mut png_chunk = |kind: &[u8; 4], data: &[u8]| {
            bytes.extend_from_slice(&(data.len() as u32).to_be_bytes());
            bytes.extend_from_slice(kind);
            bytes.extend_from_slice(data);
            bytes.extend_from_slice(&[0u8; 4]);
        };
        png_chunk(b"IHDR", &[0u8; 13]);
        png_chunk(b"tEXt", b"Keywords\0blue eyes; smile");
        png_chunk(b"tEXt", b"Comment\0hello world");
        let mut metadata_chunk = b"metadata\0".to_vec();
        metadata_chunk.extend_from_slice(
            br#"{"tags":["cat ears"],"rating":"e","source":"https://embedded.example/x","description":"from json"}"#,
        );
        png_chunk(b"tEXt", &metadata_chunk);
        png_chunk(b"IDAT", &[0u8; 11]);
        png_chunk(b"IEND", b"");
        fs::write(&media, bytes).unwrap();

        let parsed = parse(&media);
        assert_eq!(parsed.confidence, "exif");
        assert!(parsed
            .tags
            .contains(&("blue_eyes".into(), "general".into())));
        assert!(parsed.tags.contains(&("smile".into(), "general".into())));
        assert!(parsed.tags.contains(&("cat_ears".into(), "general".into())));
        assert_eq!(parsed.rating.as_deref(), Some("explicit"));
        assert_eq!(parsed.source.as_deref(), Some("https://embedded.example/x"));
        assert_eq!(parsed.description.as_deref(), Some("hello world"));
    }

    #[test]
    fn tag_normalization_and_dedupe() {
        let mut tags = Vec::new();
        push_tag(&mut tags, "  #Blue Eyes ", "general");
        push_tag(&mut tags, "blue_eyes", "character");
        for part in split_tag_string("Foo, Bar") {
            push_tag(&mut tags, part, "general");
        }
        assert_eq!(
            tags,
            vec![
                ("blue_eyes".to_owned(), "character".to_owned()),
                ("foo".to_owned(), "general".to_owned()),
                ("bar".to_owned(), "general".to_owned()),
            ]
        );
    }

    #[test]
    fn rating_map() {
        assert_eq!(normalize_rating("g"), Some("safe"));
        assert_eq!(normalize_rating("general"), Some("safe"));
        assert_eq!(normalize_rating("sensitive"), Some("safe"));
        assert_eq!(normalize_rating("2"), Some("safe"));
        assert_eq!(normalize_rating("q"), Some("questionable"));
        assert_eq!(normalize_rating("QUESTIONABLE"), Some("questionable"));
        assert_eq!(normalize_rating("3"), Some("questionable"));
        assert_eq!(normalize_rating("e"), Some("explicit"));
        assert_eq!(normalize_rating("4"), Some("explicit"));
        assert_eq!(normalize_rating("5"), Some("explicit"));
        assert_eq!(normalize_rating("unknown"), None);
    }
}
