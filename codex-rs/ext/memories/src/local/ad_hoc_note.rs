use std::fs::OpenOptions;
use std::io::Write;
use std::path::Path;

use crate::backend::AddAdHocMemoryNoteRequest;
use crate::backend::AddAdHocMemoryNoteResponse;
use crate::backend::MemoriesBackendError;

use super::LocalMemoriesBackend;
use super::path::reject_symlink;

const AD_HOC_NOTES_DIR: &[&str] = &["extensions", "ad_hoc", "notes"];
const AD_HOC_NOTE_FILENAME_MAX_BYTES: usize = 128;
const AD_HOC_NOTE_SLUG_MAX_BYTES: usize = 80;
const AD_HOC_NOTE_MAX_BYTES: usize = 16 * 1024;
const TIMESTAMP_PREFIX_LEN: usize = "YYYY-MM-DDTHH-MM-SS-".len();

pub(super) async fn add_ad_hoc_note(
    backend: &LocalMemoriesBackend,
    request: AddAdHocMemoryNoteRequest,
) -> Result<AddAdHocMemoryNoteResponse, MemoriesBackendError> {
    validate_filename(&request.filename)?;
    if request.note.trim().is_empty() {
        return Err(MemoriesBackendError::EmptyAdHocNote);
    }
    validate_note(&request.note)?;

    let notes_dir = ensure_notes_dir(backend).await?;
    let path = notes_dir.join(&request.filename);
    let mut file = match OpenOptions::new().write(true).create_new(true).open(&path) {
        Ok(file) => file,
        Err(err) if err.kind() == std::io::ErrorKind::AlreadyExists => {
            return Err(MemoriesBackendError::AdHocNoteAlreadyExists {
                filename: request.filename,
            });
        }
        Err(err) => return Err(err.into()),
    };
    file.write_all(request.note.as_bytes())?;

    Ok(AddAdHocMemoryNoteResponse {})
}

fn validate_note(note: &str) -> Result<(), MemoriesBackendError> {
    const ROOT_OPEN: &str = "<memory_update version=\"1\">";
    const ROOT_CLOSE: &str = "</memory_update>";

    let trimmed = note.trim();
    // The raw note is what lands on disk, so the cap must apply to the bytes
    // written rather than to a trimmed preview that padding can hide behind.
    if note.len() > AD_HOC_NOTE_MAX_BYTES {
        return Err(MemoriesBackendError::invalid_ad_hoc_note(format!(
            "must be at most {AD_HOC_NOTE_MAX_BYTES} bytes"
        )));
    }
    if note
        .chars()
        .any(|character| character.is_control() && !matches!(character, '\n' | '\r' | '\t'))
    {
        return Err(MemoriesBackendError::invalid_ad_hoc_note(
            "must not contain control characters other than tab or line breaks",
        ));
    }
    let Some(body) = trimmed
        .strip_prefix(ROOT_OPEN)
        .and_then(|value| value.strip_suffix(ROOT_CLOSE))
    else {
        return Err(MemoriesBackendError::invalid_ad_hoc_note(
            "expected one <memory_update version=\"1\"> root element",
        ));
    };

    let mut remaining = body.trim();
    let operation = take_text_element(&mut remaining, "operation")?;
    let target = take_text_element(&mut remaining, "target")?;
    let target = decode_xml_entities(target);
    let content = if remaining.trim_start().starts_with("<content>") {
        Some(take_text_element(&mut remaining, "content")?)
    } else {
        None
    };
    if !remaining.trim().is_empty() {
        let unexpected = remaining.trim().chars().take(40).collect::<String>();
        return Err(MemoriesBackendError::invalid_ad_hoc_note(format!(
            "unexpected content after the supported mutation fields: {unexpected:?}"
        )));
    }
    if target.trim().is_empty() {
        return Err(MemoriesBackendError::invalid_ad_hoc_note(
            "target must not be empty",
        ));
    }

    match operation.trim() {
        "add" | "update" => {
            if content.is_none_or(|value| value.trim().is_empty()) {
                return Err(MemoriesBackendError::invalid_ad_hoc_note(
                    "add and update operations require non-empty content",
                ));
            }
        }
        "delete" => {
            if content.is_some() {
                return Err(MemoriesBackendError::invalid_ad_hoc_note(
                    "delete operations must omit content",
                ));
            }
        }
        _ => {
            return Err(MemoriesBackendError::invalid_ad_hoc_note(
                "operation must be add, update, or delete",
            ));
        }
    }

    Ok(())
}

fn take_text_element<'a>(
    input: &mut &'a str,
    element: &str,
) -> Result<&'a str, MemoriesBackendError> {
    let input_trimmed = input.trim_start();
    let open = format!("<{element}>");
    let close = format!("</{element}>");
    let Some(after_open) = input_trimmed.strip_prefix(&open) else {
        return Err(MemoriesBackendError::invalid_ad_hoc_note(format!(
            "fields must appear as operation, target, then optional content; expected {open}"
        )));
    };
    let Some(close_offset) = after_open.find(&close) else {
        return Err(MemoriesBackendError::invalid_ad_hoc_note(format!(
            "missing {close}"
        )));
    };
    let value = &after_open[..close_offset];
    if value.contains('<') || value.contains('>') || !has_valid_xml_entities(value) {
        return Err(MemoriesBackendError::invalid_ad_hoc_note(format!(
            "{element} text must use valid XML escaping"
        )));
    }
    *input = &after_open[close_offset + close.len()..];
    Ok(value)
}

fn has_valid_xml_entities(value: &str) -> bool {
    let mut remaining = value;
    while let Some(offset) = remaining.find('&') {
        let after_ampersand = &remaining[offset + 1..];
        let Some(end) = after_ampersand.find(';') else {
            return false;
        };
        let entity = &after_ampersand[..end];
        let valid = matches!(entity, "amp" | "apos" | "gt" | "lt" | "quot")
            || parse_numeric_entity(entity).is_some_and(is_valid_xml_character);
        if !valid {
            return false;
        }
        remaining = &after_ampersand[end + 1..];
    }
    true
}

fn decode_xml_entities(value: &str) -> String {
    let mut decoded = String::with_capacity(value.len());
    let mut remaining = value;
    while let Some(offset) = remaining.find('&') {
        decoded.push_str(&remaining[..offset]);
        let after_ampersand = &remaining[offset + 1..];
        let Some(end) = after_ampersand.find(';') else {
            break;
        };
        let entity = &after_ampersand[..end];
        let replacement = match entity {
            "amp" => Some('&'),
            "apos" => Some('\''),
            "gt" => Some('>'),
            "lt" => Some('<'),
            "quot" => Some('"'),
            _ => parse_numeric_entity(entity),
        };
        let Some(character) = replacement else {
            break;
        };
        decoded.push(character);
        remaining = &after_ampersand[end + 1..];
    }
    decoded.push_str(remaining);
    decoded
}

fn parse_numeric_entity(entity: &str) -> Option<char> {
    let codepoint = if let Some(hex) = entity.strip_prefix("#x") {
        if hex.is_empty() || !hex.chars().all(|character| character.is_ascii_hexdigit()) {
            return None;
        }
        u32::from_str_radix(hex, 16).ok()?
    } else {
        let decimal = entity.strip_prefix('#')?;
        if decimal.is_empty() || !decimal.chars().all(|character| character.is_ascii_digit()) {
            return None;
        }
        decimal.parse::<u32>().ok()?
    };
    char::from_u32(codepoint)
}

fn is_valid_xml_character(character: char) -> bool {
    if matches!(character, '\t' | '\n' | '\r') {
        return true;
    }
    // Entity decoding is the only remaining route for a control character to
    // reach disk, so the decoded character itself must be free of them.
    !character.is_control()
        && (('\u{20}'..='\u{D7FF}').contains(&character)
            || ('\u{E000}'..='\u{FFFD}').contains(&character)
            || ('\u{10000}'..='\u{10FFFF}').contains(&character))
}

#[cfg(test)]
#[path = "ad_hoc_note_tests.rs"]
mod tests;

async fn ensure_notes_dir(
    backend: &LocalMemoriesBackend,
) -> Result<std::path::PathBuf, MemoriesBackendError> {
    ensure_directory(&backend.root).await?;
    let mut path = backend.root.clone();
    for component in AD_HOC_NOTES_DIR {
        path.push(component);
        ensure_directory(&path).await?;
    }
    Ok(path)
}

async fn ensure_directory(path: &Path) -> Result<(), MemoriesBackendError> {
    match LocalMemoriesBackend::metadata_or_none(path).await? {
        Some(metadata) => {
            reject_symlink(&path.display().to_string(), &metadata)?;
            if metadata.is_dir() {
                return Ok(());
            }
            return Err(MemoriesBackendError::invalid_path(
                path.display().to_string(),
                "must be a directory",
            ));
        }
        None => tokio::fs::create_dir(path).await?,
    }

    let Some(metadata) = LocalMemoriesBackend::metadata_or_none(path).await? else {
        return Err(MemoriesBackendError::NotFound {
            path: path.display().to_string(),
        });
    };
    reject_symlink(&path.display().to_string(), &metadata)?;
    if !metadata.is_dir() {
        return Err(MemoriesBackendError::invalid_path(
            path.display().to_string(),
            "must be a directory",
        ));
    }
    Ok(())
}

fn validate_filename(filename: &str) -> Result<(), MemoriesBackendError> {
    if filename.len() > AD_HOC_NOTE_FILENAME_MAX_BYTES {
        return Err(MemoriesBackendError::invalid_filename(
            filename,
            "must be at most 128 bytes",
        ));
    }
    let Some(stem) = filename.strip_suffix(".md") else {
        return Err(MemoriesBackendError::invalid_filename(
            filename,
            "must end with .md",
        ));
    };
    let Some(slug) = stem.get(TIMESTAMP_PREFIX_LEN..) else {
        return Err(MemoriesBackendError::invalid_filename(
            filename,
            "must use YYYY-MM-DDTHH-MM-SS-<slug>.md",
        ));
    };
    if !has_valid_timestamp_prefix(stem) {
        return Err(MemoriesBackendError::invalid_filename(
            filename,
            "must use YYYY-MM-DDTHH-MM-SS-<slug>.md",
        ));
    }
    if slug.is_empty() || slug.len() > AD_HOC_NOTE_SLUG_MAX_BYTES {
        return Err(MemoriesBackendError::invalid_filename(
            filename,
            "slug must be 1 to 80 bytes",
        ));
    }
    if !slug
        .bytes()
        .all(|byte| byte.is_ascii_lowercase() || byte.is_ascii_digit() || byte == b'-')
    {
        return Err(MemoriesBackendError::invalid_filename(
            filename,
            "slug must contain only lowercase ASCII letters, digits, or hyphens",
        ));
    }

    Ok(())
}

fn has_valid_timestamp_prefix(stem: &str) -> bool {
    let bytes = stem.as_bytes();
    bytes.len() > TIMESTAMP_PREFIX_LEN
        && bytes[4] == b'-'
        && bytes[7] == b'-'
        && bytes[10] == b'T'
        && bytes[13] == b'-'
        && bytes[16] == b'-'
        && bytes[19] == b'-'
        && are_digits(&bytes[0..4])
        && are_digits(&bytes[5..7])
        && are_digits(&bytes[8..10])
        && are_digits(&bytes[11..13])
        && are_digits(&bytes[14..16])
        && are_digits(&bytes[17..19])
}

fn are_digits(bytes: &[u8]) -> bool {
    bytes.iter().all(u8::is_ascii_digit)
}
