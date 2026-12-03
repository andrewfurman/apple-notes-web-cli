//! Minimal decoder for Apple Notes CloudKit fields and gzipped NoteStoreProto protobuf payloads.
//!
//! Apple Notes stores rich text inside a gzip-compressed protobuf:
//!   NoteStoreProto { 2: Document }
//!   Document       { 3: Note }
//!   Note           { 2: string note_text }

use base64::Engine;
use flate2::read::GzDecoder;
use std::io::Read;

/// Decode a base64-encoded UTF-8 string field (e.g., `TitleEncrypted` or `SnippetEncrypted`).
pub fn decode_base64_utf8(raw: &str) -> Option<String> {
    let bytes = base64::engine::general_purpose::STANDARD
        .decode(raw.trim())
        .ok()?;
    let text = String::from_utf8(bytes).ok()?;
    let trimmed = text.trim().to_string();
    if trimmed.is_empty() {
        None
    } else {
        Some(trimmed)
    }
}

/// Decode a base64-encoded Apple Notes `TextDataEncrypted` / `TextData` payload into plain text.
pub fn decode_note_text_data(raw_b64: &str) -> Option<String> {
    let compressed = base64::engine::general_purpose::STANDARD
        .decode(raw_b64.trim())
        .ok()?;
    decode_note_bytes(&compressed)
}

/// Decode raw (possibly gzipped) Apple Notes protobuf bytes into plain text.
pub fn decode_note_bytes(data: &[u8]) -> Option<String> {
    if data.is_empty() {
        return None;
    }

    // Gunzip if gzip magic bytes (0x1f, 0x8b) are present
    let proto_bytes: Vec<u8> = if data.len() >= 2 && data[0] == 0x1f && data[1] == 0x8b {
        let mut decoder = GzDecoder::new(data);
        let mut out = Vec::new();
        if decoder.read_to_end(&mut out).is_err() {
            return None;
        }
        out
    } else {
        data.to_vec()
    };

    // Standard NoteStoreProto -> Document (field 2) -> Note (field 3) -> note_text (field 2)
    if let Some(doc) = find_length_delimited(&proto_bytes, 2) {
        if let Some(note) = find_length_delimited(doc, 3) {
            if let Some(text_bytes) = find_length_delimited(note, 2) {
                if let Ok(s) = std::str::from_utf8(text_bytes) {
                    let cleaned = clean_note_text(s);
                    if !cleaned.is_empty() {
                        return Some(cleaned);
                    }
                }
            }
        }
    }

    // Fallback: if payload was directly a Note message (field 2 = note_text)
    if let Some(text_bytes) = find_length_delimited(&proto_bytes, 2) {
        if let Ok(s) = std::str::from_utf8(text_bytes) {
            let cleaned = clean_note_text(s);
            if !cleaned.is_empty() {
                return Some(cleaned);
            }
        }
    }

    // Final fallback: plain UTF-8 text
    if let Ok(s) = std::str::from_utf8(&proto_bytes) {
        let cleaned = clean_note_text(s);
        if !cleaned.is_empty() {
            return Some(cleaned);
        }
    }

    None
}

fn clean_note_text(raw: &str) -> String {
    // Strip Apple's object replacement character (U+FFFC) used for inline attachments
    raw.replace('\u{fffc}', "").trim().to_string()
}

/// Walk protobuf wire format and return the first length-delimited (wire type 2) value for `target_field`.
fn find_length_delimited(mut buf: &[u8], target_field: u64) -> Option<&[u8]> {
    while !buf.is_empty() {
        let (tag, rest) = read_varint(buf)?;
        let field_num = tag >> 3;
        let wire_type = tag & 0x7;
        buf = rest;

        match wire_type {
            0 => {
                // Varint
                let (_, r) = read_varint(buf)?;
                buf = r;
            }
            1 => {
                // 64-bit fixed
                if buf.len() < 8 {
                    return None;
                }
                buf = &buf[8..];
            }
            2 => {
                // Length-delimited
                let (len, r) = read_varint(buf)?;
                let len = usize::try_from(len).ok()?;
                if r.len() < len {
                    return None;
                }
                let (val, next) = r.split_at(len);
                if field_num == target_field {
                    return Some(val);
                }
                buf = next;
            }
            5 => {
                // 32-bit fixed
                if buf.len() < 4 {
                    return None;
                }
                buf = &buf[4..];
            }
            _ => return None,
        }
    }
    None
}

fn read_varint(buf: &[u8]) -> Option<(u64, &[u8])> {
    let mut result: u64 = 0;
    let mut shift = 0u32;
    for (i, &byte) in buf.iter().enumerate() {
        if shift >= 64 {
            return None;
        }
        result |= u64::from(byte & 0x7f) << shift;
        if (byte & 0x80) == 0 {
            return Some((result, &buf[i + 1..]));
        }
        shift += 7;
    }
    None
}

/// Helper used in tests to encode a synthetic gzipped `NoteStoreProto` protobuf.
#[cfg(test)]
pub fn encode_test_note_proto(text: &str) -> String {
    use flate2::write::GzEncoder;
    use flate2::Compression;
    use std::io::Write;

    fn encode_varint(mut v: u64, out: &mut Vec<u8>) {
        loop {
            let mut b = (v & 0x7f) as u8;
            v >>= 7;
            if v != 0 {
                b |= 0x80;
            }
            out.push(b);
            if v == 0 {
                break;
            }
        }
    }

    fn encode_ld(field: u64, payload: &[u8]) -> Vec<u8> {
        let mut out = Vec::new();
        encode_varint((field << 3) | 2, &mut out);
        encode_varint(payload.len() as u64, &mut out);
        out.extend_from_slice(payload);
        out
    }

    let note = encode_ld(2, text.as_bytes());
    let doc = encode_ld(3, &note);
    let store = encode_ld(2, &doc);

    let mut enc = GzEncoder::new(Vec::new(), Compression::default());
    enc.write_all(&store).unwrap();
    let gz = enc.finish().unwrap();
    base64::engine::general_purpose::STANDARD.encode(gz)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn decodes_gzipped_note_store_proto() {
        let encoded = encode_test_note_proto("Trader Joe's\n- Oat milk\n- Bananas\n- Coffee");
        let decoded = decode_note_text_data(&encoded).unwrap();
        assert_eq!(decoded, "Trader Joe's\n- Oat milk\n- Bananas\n- Coffee");
    }

    #[test]
    fn decodes_base64_title() {
        let b64 = base64::engine::general_purpose::STANDARD.encode("Packing List");
        assert_eq!(decode_base64_utf8(&b64).as_deref(), Some("Packing List"));
    }
}
