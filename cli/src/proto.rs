//! Apple Notes CloudKit field & gzipped NoteStoreProto protobuf codec.
//!
//! Structure observed on live iCloud Notes (`com.apple.notes`):
//!   NoteStoreProto { 1: varint, 2: Document }
//!   Document       { 1: varint, 2: varint, 3: Note }
//!   Note           { 2: string note_text, 3: repeated CRDT..., 5: repeated AttributeRun }
//!   AttributeRun   { 1: int32 length (UTF-16 code units), 2: ParagraphStyle, ... }
//!   ParagraphStyle { 1: int32 style_type (0=title, 103=checklist), 5: Checklist, ... }
//!   Checklist      { 1: bytes uuid (16 bytes), 2: int32 done (0 or 1) }

use anyhow::{anyhow, bail, Result};
use base64::Engine;
use flate2::read::GzDecoder;
use flate2::write::GzEncoder;
use flate2::Compression;
use serde::{Deserialize, Serialize};
use std::io::{Read, Write};
use std::time::{SystemTime, UNIX_EPOCH};

pub const STYLE_TITLE: u64 = 0;
pub const STYLE_CHECKLIST: u64 = 103;

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct NoteLine {
    pub line: usize,
    pub text: String,
    pub is_checklist: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub checked: Option<bool>,
}

#[derive(Debug, Clone)]
pub struct DecodedNote {
    pub text: String,
    pub lines: Vec<NoteLine>,
}

#[derive(Debug, Clone)]
struct RawField {
    field_num: u64,
    wire_type: u64,
    varint: u64,
    bytes: Vec<u8>,
}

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

pub fn encode_base64_utf8(text: &str) -> String {
    base64::engine::general_purpose::STANDARD.encode(text.as_bytes())
}

/// Decode a base64-encoded Apple Notes `TextDataEncrypted` / `TextData` payload into text + checklist lines.
pub fn decode_note_full(raw_b64: &str) -> Option<DecodedNote> {
    let compressed = base64::engine::general_purpose::STANDARD
        .decode(raw_b64.trim())
        .ok()?;
    let proto_bytes = maybe_gunzip(&compressed)?;

    // Standard NoteStoreProto -> Document (2) -> Note (3)
    let note_bytes = find_length_delimited(&proto_bytes, 2)
        .and_then(|doc| find_length_delimited(doc, 3))
        .unwrap_or(&proto_bytes);

    let note_fields = parse_raw_fields(note_bytes).ok()?;
    let text_raw = note_fields
        .iter()
        .find(|f| f.field_num == 2 && f.wire_type == 2)
        .and_then(|f| std::str::from_utf8(&f.bytes).ok())
        .or_else(|| std::str::from_utf8(&proto_bytes).ok())?;

    let text = text_raw.replace('\u{fffc}', "");

    // Build UTF-16 offset -> checklist state map from AttributeRuns (field 5)
    let mut run_styles: Vec<(usize, usize, bool, Option<bool>)> = Vec::new();
    let mut utf16_pos = 0usize;
    for f in note_fields
        .iter()
        .filter(|f| f.field_num == 5 && f.wire_type == 2)
    {
        if let Ok(rf) = parse_raw_fields(&f.bytes) {
            let len = rf
                .iter()
                .find(|x| x.field_num == 1 && x.wire_type == 0)
                .map(|x| x.varint as usize)
                .unwrap_or(0);
            let mut is_cl = false;
            let mut done = None;
            if let Some(ps) = rf.iter().find(|x| x.field_num == 2 && x.wire_type == 2) {
                if let Ok(psf) = parse_raw_fields(&ps.bytes) {
                    let st = psf
                        .iter()
                        .find(|x| x.field_num == 1 && x.wire_type == 0)
                        .map(|x| x.varint);
                    if st == Some(STYLE_CHECKLIST) {
                        is_cl = true;
                        done = Some(false);
                    }
                    if let Some(cl) = psf.iter().find(|x| x.field_num == 5 && x.wire_type == 2) {
                        is_cl = true;
                        if let Ok(clf) = parse_raw_fields(&cl.bytes) {
                            let d = clf
                                .iter()
                                .find(|x| x.field_num == 2 && x.wire_type == 0)
                                .map(|x| x.varint != 0)
                                .unwrap_or(false);
                            done = Some(d);
                        }
                    }
                }
            }
            let start = utf16_pos;
            utf16_pos += len;
            run_styles.push((start, utf16_pos, is_cl, done));
        }
    }

    // Walk lines with their UTF-16 ranges to attach checklist status cleanly
    let mut lines = Vec::new();
    let mut cur_u16 = 0usize;
    for (idx, segment) in text.split('\n').enumerate() {
        let seg_u16 = segment.encode_utf16().count();
        let line_start = cur_u16;
        let line_end = cur_u16 + seg_u16 + 1; // include trailing newline
        cur_u16 = line_end;

        // Determine if any run overlapping this line has checklist style
        let mut is_cl = false;
        let mut checked = None;
        for &(rs, re, rcl, rdone) in &run_styles {
            if re > line_start && rs < line_end && rcl {
                is_cl = true;
                checked = rdone;
                break;
            }
        }
        lines.push(NoteLine {
            line: idx + 1,
            text: segment.to_string(),
            is_checklist: is_cl,
            checked,
        });
    }

    // Drop a single trailing empty line caused by a final '\n'
    if lines.len() > 1
        && lines
            .last()
            .is_some_and(|l| l.text.is_empty() && !l.is_checklist)
    {
        lines.pop();
    }

    Some(DecodedNote {
        text: text.trim_end().to_string(),
        lines,
    })
}

/// Losslessly toggle `Checklist.done` on the AttributeRuns overlapping `target_line` (1-based)
/// while preserving every other byte/field (including CRDT field 3) in `NoteStoreProto`.
pub fn toggle_checklist_in_proto(raw_b64: &str, target_line: usize, done: bool) -> Result<String> {
    let compressed = base64::engine::general_purpose::STANDARD
        .decode(raw_b64.trim())
        .map_err(|e| anyhow!("invalid base64 note data: {e}"))?;
    let proto_bytes =
        maybe_gunzip(&compressed).ok_or_else(|| anyhow!("failed to gunzip note protobuf"))?;

    let mut store_fields = parse_raw_fields(&proto_bytes)?;
    let doc_field = store_fields
        .iter_mut()
        .find(|f| f.field_num == 2 && f.wire_type == 2)
        .ok_or_else(|| anyhow!("NoteStoreProto missing Document field"))?;
    let mut doc_fields = parse_raw_fields(&doc_field.bytes)?;
    let note_field = doc_fields
        .iter_mut()
        .find(|f| f.field_num == 3 && f.wire_type == 2)
        .ok_or_else(|| anyhow!("Document missing Note field"))?;
    let mut note_fields = parse_raw_fields(&note_field.bytes)?;

    let text = note_fields
        .iter()
        .find(|f| f.field_num == 2 && f.wire_type == 2)
        .and_then(|f| std::str::from_utf8(&f.bytes).ok())
        .ok_or_else(|| anyhow!("Note missing text field"))?
        .to_string();

    // Compute UTF-16 range [line_start, line_end) for target_line (1-based)
    let mut cur_u16 = 0usize;
    let mut target_range = None;
    for (idx, seg) in text.split('\n').enumerate() {
        let seg_u16 = seg.encode_utf16().count();
        let start = cur_u16;
        let end = cur_u16 + seg_u16 + 1;
        cur_u16 = end;
        if idx + 1 == target_line {
            target_range = Some((start, end));
            break;
        }
    }
    let (line_start, line_end) =
        target_range.ok_or_else(|| anyhow!("line {target_line} does not exist in note"))?;

    let mut utf16_pos = 0usize;
    let mut touched = 0usize;
    for f in note_fields
        .iter_mut()
        .filter(|f| f.field_num == 5 && f.wire_type == 2)
    {
        let mut rf = parse_raw_fields(&f.bytes)?;
        let len = rf
            .iter()
            .find(|x| x.field_num == 1 && x.wire_type == 0)
            .map(|x| x.varint as usize)
            .unwrap_or(0);
        let run_start = utf16_pos;
        let run_end = utf16_pos + len;
        utf16_pos = run_end;

        if run_end > line_start && run_start < line_end {
            // Update or add ParagraphStyle (field 2) -> Checklist (field 5) -> done (field 2)
            let ps_field = if let Some(existing) =
                rf.iter_mut().find(|x| x.field_num == 2 && x.wire_type == 2)
            {
                existing
            } else {
                rf.push(RawField {
                    field_num: 2,
                    wire_type: 2,
                    varint: 0,
                    bytes: Vec::new(),
                });
                rf.last_mut().unwrap()
            };
            let mut psf = if ps_field.bytes.is_empty() {
                Vec::new()
            } else {
                parse_raw_fields(&ps_field.bytes)?
            };
            if let Some(st) = psf
                .iter_mut()
                .find(|x| x.field_num == 1 && x.wire_type == 0)
            {
                st.varint = STYLE_CHECKLIST;
            } else {
                psf.push(RawField {
                    field_num: 1,
                    wire_type: 0,
                    varint: STYLE_CHECKLIST,
                    bytes: Vec::new(),
                });
            }
            if let Some(cl) = psf
                .iter_mut()
                .find(|x| x.field_num == 5 && x.wire_type == 2)
            {
                let mut clf = parse_raw_fields(&cl.bytes)?;
                if let Some(d) = clf
                    .iter_mut()
                    .find(|x| x.field_num == 2 && x.wire_type == 0)
                {
                    d.varint = u64::from(done);
                } else {
                    clf.push(RawField {
                        field_num: 2,
                        wire_type: 0,
                        varint: u64::from(done),
                        bytes: Vec::new(),
                    });
                }
                cl.bytes = serialize_raw_fields(&clf);
            } else {
                let cl_fields = vec![
                    RawField {
                        field_num: 1,
                        wire_type: 2,
                        varint: 0,
                        bytes: pseudo_uuid_bytes(target_line as u64),
                    },
                    RawField {
                        field_num: 2,
                        wire_type: 0,
                        varint: u64::from(done),
                        bytes: Vec::new(),
                    },
                ];
                psf.push(RawField {
                    field_num: 5,
                    wire_type: 2,
                    varint: 0,
                    bytes: serialize_raw_fields(&cl_fields),
                });
            }
            ps_field.bytes = serialize_raw_fields(&psf);
            f.bytes = serialize_raw_fields(&rf);
            touched += 1;
        }
    }

    if touched == 0 {
        bail!("no AttributeRun found covering line {target_line}");
    }

    note_field.bytes = serialize_raw_fields(&note_fields);
    doc_field.bytes = serialize_raw_fields(&doc_fields);
    let rebuilt = serialize_raw_fields(&store_fields);
    gzip_base64(&rebuilt)
}

/// Build a fresh gzipped `NoteStoreProto` from structured lines (preserving title + checklist items).
pub fn build_note_proto(lines: &[NoteLine]) -> Result<String> {
    let mut full_text = String::new();
    let mut runs: Vec<Vec<u8>> = Vec::new();

    for (idx, line) in lines.iter().enumerate() {
        let mut chunk = line.text.clone();
        if idx + 1 < lines.len() {
            chunk.push('\n');
        }
        let u16_len = chunk.encode_utf16().count() as u64;
        full_text.push_str(&chunk);
        if u16_len == 0 {
            continue;
        }

        let mut rf = vec![RawField {
            field_num: 1,
            wire_type: 0,
            varint: u16_len,
            bytes: Vec::new(),
        }];

        if line.is_checklist {
            let cl = serialize_raw_fields(&[
                RawField {
                    field_num: 1,
                    wire_type: 2,
                    varint: 0,
                    bytes: pseudo_uuid_bytes(idx as u64 + 1),
                },
                RawField {
                    field_num: 2,
                    wire_type: 0,
                    varint: u64::from(line.checked.unwrap_or(false)),
                    bytes: Vec::new(),
                },
            ]);
            let ps = serialize_raw_fields(&[
                RawField {
                    field_num: 1,
                    wire_type: 0,
                    varint: STYLE_CHECKLIST,
                    bytes: Vec::new(),
                },
                RawField {
                    field_num: 5,
                    wire_type: 2,
                    varint: 0,
                    bytes: cl,
                },
            ]);
            rf.push(RawField {
                field_num: 2,
                wire_type: 2,
                varint: 0,
                bytes: ps,
            });
        } else if idx == 0 {
            let ps = serialize_raw_fields(&[RawField {
                field_num: 1,
                wire_type: 0,
                varint: STYLE_TITLE,
                bytes: Vec::new(),
            }]);
            rf.push(RawField {
                field_num: 2,
                wire_type: 2,
                varint: 0,
                bytes: ps,
            });
        }

        runs.push(serialize_raw_fields(&rf));
    }

    let mut note_fields = vec![RawField {
        field_num: 2,
        wire_type: 2,
        varint: 0,
        bytes: full_text.into_bytes(),
    }];
    for run in runs {
        note_fields.push(RawField {
            field_num: 5,
            wire_type: 2,
            varint: 0,
            bytes: run,
        });
    }
    let note_bytes = serialize_raw_fields(&note_fields);

    let doc_bytes = serialize_raw_fields(&[
        RawField {
            field_num: 1,
            wire_type: 0,
            varint: 0,
            bytes: Vec::new(),
        },
        RawField {
            field_num: 2,
            wire_type: 0,
            varint: 0,
            bytes: Vec::new(),
        },
        RawField {
            field_num: 3,
            wire_type: 2,
            varint: 0,
            bytes: note_bytes,
        },
    ]);

    let store_bytes = serialize_raw_fields(&[
        RawField {
            field_num: 1,
            wire_type: 0,
            varint: 0,
            bytes: Vec::new(),
        },
        RawField {
            field_num: 2,
            wire_type: 2,
            varint: 0,
            bytes: doc_bytes,
        },
    ]);

    gzip_base64(&store_bytes)
}

fn pseudo_uuid_bytes(salt: u64) -> Vec<u8> {
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_nanos())
        .unwrap_or(0);
    let hi = (nanos as u64) ^ salt.wrapping_mul(0x9E37_79B9_7F4A_7C15);
    let lo = ((nanos >> 64) as u64) ^ salt.wrapping_mul(0xBF58_476D_1CE4_E5B9);
    let mut out = [0u8; 16];
    out[..8].copy_from_slice(&hi.to_be_bytes());
    out[8..].copy_from_slice(&lo.to_be_bytes());
    out[6] = (out[6] & 0x0f) | 0x40; // UUID v4
    out[8] = (out[8] & 0x3f) | 0x80; // variant 1
    out.to_vec()
}

fn maybe_gunzip(data: &[u8]) -> Option<Vec<u8>> {
    if data.is_empty() {
        return None;
    }
    if data.len() >= 2 && data[0] == 0x1f && data[1] == 0x8b {
        let mut decoder = GzDecoder::new(data);
        let mut out = Vec::new();
        decoder.read_to_end(&mut out).ok()?;
        Some(out)
    } else {
        Some(data.to_vec())
    }
}

fn gzip_base64(raw: &[u8]) -> Result<String> {
    let mut enc = GzEncoder::new(Vec::new(), Compression::default());
    enc.write_all(raw)?;
    let gz = enc.finish()?;
    Ok(base64::engine::general_purpose::STANDARD.encode(gz))
}

fn parse_raw_fields(mut buf: &[u8]) -> Result<Vec<RawField>> {
    let mut fields = Vec::new();
    while !buf.is_empty() {
        let (tag, rest) = read_varint(buf).ok_or_else(|| anyhow!("truncated protobuf tag"))?;
        let field_num = tag >> 3;
        let wire_type = tag & 0x7;
        buf = rest;
        match wire_type {
            0 => {
                let (v, r) = read_varint(buf).ok_or_else(|| anyhow!("truncated varint"))?;
                fields.push(RawField {
                    field_num,
                    wire_type,
                    varint: v,
                    bytes: Vec::new(),
                });
                buf = r;
            }
            1 => {
                if buf.len() < 8 {
                    bail!("truncated 64-bit field");
                }
                fields.push(RawField {
                    field_num,
                    wire_type,
                    varint: 0,
                    bytes: buf[..8].to_vec(),
                });
                buf = &buf[8..];
            }
            2 => {
                let (len, r) = read_varint(buf).ok_or_else(|| anyhow!("truncated length"))?;
                let len = usize::try_from(len)?;
                if r.len() < len {
                    bail!("truncated length-delimited field");
                }
                fields.push(RawField {
                    field_num,
                    wire_type,
                    varint: 0,
                    bytes: r[..len].to_vec(),
                });
                buf = &r[len..];
            }
            5 => {
                if buf.len() < 4 {
                    bail!("truncated 32-bit field");
                }
                fields.push(RawField {
                    field_num,
                    wire_type,
                    varint: 0,
                    bytes: buf[..4].to_vec(),
                });
                buf = &buf[4..];
            }
            _ => bail!("unsupported protobuf wire type {wire_type}"),
        }
    }
    Ok(fields)
}

fn serialize_raw_fields(fields: &[RawField]) -> Vec<u8> {
    let mut out = Vec::new();
    for f in fields {
        encode_varint((f.field_num << 3) | f.wire_type, &mut out);
        match f.wire_type {
            0 => encode_varint(f.varint, &mut out),
            1 | 5 => out.extend_from_slice(&f.bytes),
            2 => {
                encode_varint(f.bytes.len() as u64, &mut out);
                out.extend_from_slice(&f.bytes);
            }
            _ => {}
        }
    }
    out
}

fn find_length_delimited(mut buf: &[u8], target_field: u64) -> Option<&[u8]> {
    while !buf.is_empty() {
        let (tag, rest) = read_varint(buf)?;
        let field_num = tag >> 3;
        let wire_type = tag & 0x7;
        buf = rest;
        match wire_type {
            0 => {
                let (_, r) = read_varint(buf)?;
                buf = r;
            }
            1 => {
                if buf.len() < 8 {
                    return None;
                }
                buf = &buf[8..];
            }
            2 => {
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn roundtrips_checklist_and_toggles_done_losslessly() {
        let lines = vec![
            NoteLine {
                line: 1,
                text: "Trader Joe's".into(),
                is_checklist: false,
                checked: None,
            },
            NoteLine {
                line: 2,
                text: "Sparkling water".into(),
                is_checklist: true,
                checked: Some(false),
            },
            NoteLine {
                line: 3,
                text: "Pancakes".into(),
                is_checklist: true,
                checked: Some(true),
            },
        ];
        let encoded = build_note_proto(&lines).unwrap();
        let decoded = decode_note_full(&encoded).unwrap();
        assert_eq!(decoded.lines.len(), 3);
        assert!(!decoded.lines[0].is_checklist);
        assert_eq!(decoded.lines[1].text, "Sparkling water");
        assert_eq!(decoded.lines[1].checked, Some(false));
        assert_eq!(decoded.lines[2].checked, Some(true));

        // Toggle line 2 -> checked
        let toggled = toggle_checklist_in_proto(&encoded, 2, true).unwrap();
        let decoded2 = decode_note_full(&toggled).unwrap();
        assert_eq!(decoded2.lines[1].checked, Some(true));
        assert_eq!(decoded2.lines[2].checked, Some(true));
    }
}
