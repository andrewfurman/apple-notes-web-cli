//! iCloud web session validation and CloudKit (`com.apple.notes`) client.
//! Supports read, incremental sync, create, line-level update/checklist edits, and sharing.
//! Purposefully does NOT implement note deletion.

use crate::cache::SyncCache;
use crate::cookies::{apply_set_cookies, cookie_header_for_host};
use crate::proto::{
    build_note_proto, decode_base64_utf8, decode_note_full, encode_base64_utf8, NoteLine,
};
use crate::session::SessionFile;
use anyhow::{anyhow, bail, Context, Result};
use chrono::{DateTime, Utc};
use chrono_tz::America::New_York;
use reqwest::blocking::Client;
use reqwest::header::{COOKIE, ORIGIN, REFERER, SET_COOKIE, USER_AGENT};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::collections::HashMap;
use std::time::{Duration, SystemTime, UNIX_EPOCH};
use url::Url;

pub const DEFAULT_SETUP_URL: &str = "https://setup.icloud.com";
const ICLOUD_ORIGIN: &str = "https://www.icloud.com";
const ICLOUD_REFERER: &str = "https://www.icloud.com/";
const DEFAULT_UA: &str = "Mozilla/5.0 (Macintosh; Intel Mac OS X 10_15_7) AppleWebKit/605.1.15 (KHTML, like Gecko) Version/18.0 Safari/605.1.15";
const MAX_CHANGE_PAGES: usize = 50;

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ValidationResult {
    pub authenticated: bool,
    pub apple_id: Option<String>,
    pub full_name: Option<String>,
    pub dsid: Option<String>,
    pub ckdatabasews_url: Option<String>,
    pub cookies_rotated: usize,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct NoteFolder {
    pub id: String,
    pub name: String,
    pub shared: bool,
    pub parent_id: Option<String>,
    pub modified_at: Option<String>,
    pub modified_at_et: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct NoteItem {
    pub id: String,
    pub title: String,
    pub snippet: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub body: Option<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub lines: Vec<NoteLine>,
    pub folder_id: Option<String>,
    pub folder_name: Option<String>,
    pub shared: bool,
    pub pinned: bool,
    pub locked: bool,
    pub created_at: Option<String>,
    pub modified_at: Option<String>,
    pub modified_at_et: Option<String>,
    #[serde(default)]
    pub modified_ms: i64,
    // Internal CloudKit sync/write metadata (stored in cache, hidden from CLI JSON output when needed)
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub record_change_tag: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub zone_name: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub zone_owner: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub raw_text_data_b64: Option<String>,
}

impl NoteItem {
    /// Return a public copy without internal CloudKit sync/protobuf fields.
    pub fn public_view(&self, include_body: bool) -> NoteItem {
        let mut c = self.clone();
        if !include_body {
            c.body = None;
            c.lines.clear();
        }
        c.record_change_tag = None;
        c.zone_name = None;
        c.zone_owner = None;
        c.raw_text_data_b64 = None;
        c
    }

    pub fn db_name(&self) -> &'static str {
        if self.shared {
            "shared"
        } else {
            "private"
        }
    }

    pub fn zone_id_json(&self) -> Value {
        let mut z = json!({
            "zoneName": self.zone_name.as_deref().unwrap_or("Notes"),
        });
        if let Some(ref owner) = self.zone_owner {
            z["ownerRecordName"] = Value::String(owner.clone());
        }
        z
    }
}

pub struct ICloudClient {
    http: Client,
}

impl ICloudClient {
    pub fn new() -> Result<Self> {
        let http = Client::builder()
            .timeout(Duration::from_secs(30))
            .build()
            .context("failed to build HTTP client")?;
        Ok(Self { http })
    }

    pub fn validate(&self, session: &mut SessionFile) -> Result<ValidationResult> {
        let base = session
            .setup_url
            .as_deref()
            .unwrap_or(DEFAULT_SETUP_URL)
            .trim_end_matches('/');
        let url_str = format!("{base}/setup/ws/1/validate");
        let parsed = Url::parse(&url_str).context("invalid setup URL")?;
        let host = parsed.host_str().unwrap_or("setup.icloud.com");
        let cookie_hdr = cookie_header_for_host(&session.cookies, host);
        if cookie_hdr.is_empty() {
            bail!(
                "no cookies available for {host}; sign in with `apple-notes-web-cli auth cookies`"
            );
        }

        let resp = self
            .http
            .post(&url_str)
            .header(COOKIE, cookie_hdr)
            .header(ORIGIN, ICLOUD_ORIGIN)
            .header(REFERER, ICLOUD_REFERER)
            .header(USER_AGENT, DEFAULT_UA)
            .send()
            .context("failed to reach iCloud validate endpoint")?;

        let status = resp.status();
        let set_cookies: Vec<String> = resp
            .headers()
            .get_all(SET_COOKIE)
            .iter()
            .filter_map(|v| v.to_str().ok().map(String::from))
            .collect();
        let cookies_rotated = apply_set_cookies(&mut session.cookies, &set_cookies);

        if !status.is_success() {
            bail!(
                "iCloud session validation failed (HTTP {}); re-export cookies from icloud.com and run `auth cookies`",
                status.as_u16()
            );
        }

        let body: Value = resp
            .json()
            .context("iCloud validate response was not valid JSON")?;

        let ds_info = body.get("dsInfo").unwrap_or(&Value::Null);
        let apple_id = ds_info
            .get("appleId")
            .and_then(Value::as_str)
            .map(String::from);
        let full_name = ds_info
            .get("fullName")
            .and_then(Value::as_str)
            .map(String::from);
        let dsid = ds_info.get("dsid").and_then(|v| {
            v.as_str()
                .map(String::from)
                .or_else(|| v.as_i64().map(|n| n.to_string()))
        });

        let ck_url = body
            .pointer("/webservices/ckdatabasews/url")
            .and_then(Value::as_str)
            .map(|s| s.trim_end_matches('/').to_string());

        if apple_id.is_none() && ck_url.is_none() {
            bail!("iCloud session appears expired (missing dsInfo / ckdatabasews in validate response)");
        }

        session.apple_id = apple_id.clone().or_else(|| session.apple_id.clone());
        session.full_name = full_name.clone().or_else(|| session.full_name.clone());
        session.dsid = dsid.clone().or_else(|| session.dsid.clone());
        if let Some(ref u) = ck_url {
            session.ckdatabasews_url = Some(u.clone());
        }
        session.updated_at = Utc::now().to_rfc3339();

        Ok(ValidationResult {
            authenticated: true,
            apple_id: session.apple_id.clone(),
            full_name: session.full_name.clone(),
            dsid: session.dsid.clone(),
            ckdatabasews_url: session.ckdatabasews_url.clone(),
            cookies_rotated,
        })
    }

    /// Incrementally sync private and/or shared Notes zones into `cache`, then return sorted folders & notes.
    pub fn sync_all(
        &self,
        session: &mut SessionFile,
        cache: &mut SyncCache,
        include_private: bool,
        include_shared: bool,
    ) -> Result<(Vec<NoteFolder>, Vec<NoteItem>)> {
        if session.ckdatabasews_url.is_none() {
            self.validate(session)?;
        }
        let ck_base = session
            .ckdatabasews_url
            .clone()
            .ok_or_else(|| anyhow!("missing ckdatabasews URL after session validation"))?;

        if include_private {
            self.sync_database(&ck_base, "private", false, session, cache)?;
        }
        if include_shared {
            match self.sync_database(&ck_base, "shared", true, session, cache) {
                Ok(()) => {}
                Err(_) if include_private => {}
                Err(e) => return Err(e),
            }
        }

        let folder_map: HashMap<String, String> = cache
            .folders
            .values()
            .map(|f| (f.id.clone(), f.name.clone()))
            .collect();

        let mut folders: Vec<NoteFolder> = cache
            .folders
            .values()
            .filter(|f| (include_private && !f.shared) || (include_shared && f.shared))
            .cloned()
            .collect();
        let mut notes: Vec<NoteItem> = cache
            .notes
            .values()
            .filter(|n| (include_private && !n.shared) || (include_shared && n.shared))
            .cloned()
            .collect();

        for note in &mut notes {
            if let Some(ref fid) = note.folder_id {
                if let Some(fname) = folder_map.get(fid) {
                    note.folder_name = Some(fname.clone());
                }
            }
        }

        // Always sort newest-modified first
        notes.sort_by_key(|b| std::cmp::Reverse(b.modified_ms));
        folders.sort_by_key(|a| a.name.to_lowercase());

        Ok((folders, notes))
    }

    /// Create a brand-new note in the user's private `Notes` zone.
    pub fn create_note(
        &self,
        session: &mut SessionFile,
        title: &str,
        lines: &[NoteLine],
        folder_id: Option<&str>,
    ) -> Result<NoteItem> {
        if session.ckdatabasews_url.is_none() {
            self.validate(session)?;
        }
        let ck_base = session
            .ckdatabasews_url
            .clone()
            .ok_or_else(|| anyhow!("missing ckdatabasews URL"))?;

        let now_ms = Utc::now().timestamp_millis();
        let record_name = new_uuid_upper();
        let proto_b64 = build_note_proto(lines)?;
        let snippet = derive_snippet(lines);
        let folder_ref = folder_id.unwrap_or("DefaultFolder-CloudKit");
        let zone_id = json!({ "zoneName": "Notes" });

        let payload = json!({
            "zoneID": zone_id,
            "operations": [{
                "operationType": "create",
                "record": {
                    "recordName": record_name,
                    "recordType": "Note",
                    "fields": {
                        "TitleEncrypted": { "value": encode_base64_utf8(title), "type": "ENCRYPTED_BYTES" },
                        "SnippetEncrypted": { "value": encode_base64_utf8(&snippet), "type": "ENCRYPTED_BYTES" },
                        "TextDataEncrypted": { "value": proto_b64, "type": "ENCRYPTED_BYTES" },
                        "CreationDate": { "value": now_ms, "type": "TIMESTAMP" },
                        "ModificationDate": { "value": now_ms, "type": "TIMESTAMP" },
                        "Deleted": { "value": 0, "type": "INT64" },
                        "Folder": {
                            "value": { "recordName": folder_ref, "action": "NONE", "zoneID": zone_id },
                            "type": "REFERENCE"
                        },
                        "Folders": {
                            "value": [{ "recordName": folder_ref, "action": "NONE", "zoneID": zone_id }],
                            "type": "REFERENCE_LIST"
                        }
                    }
                }
            }]
        });

        let url = format!(
            "{}/database/1/com.apple.notes/production/private/records/modify",
            ck_base.trim_end_matches('/')
        );
        let resp = self.post_ck(&url, &payload, session)?;
        let rec = extract_modified_record(&resp)?;
        parse_note_record(rec, false, Some("Notes"), None)
            .ok_or_else(|| anyhow!("failed to parse created note from CloudKit response"))
    }

    /// Update an existing private or shared note in place.
    pub fn update_note(
        &self,
        session: &mut SessionFile,
        note: &NoteItem,
        new_title: &str,
        new_snippet: &str,
        new_proto_b64: &str,
    ) -> Result<NoteItem> {
        if session.ckdatabasews_url.is_none() {
            self.validate(session)?;
        }
        let ck_base = session
            .ckdatabasews_url
            .clone()
            .ok_or_else(|| anyhow!("missing ckdatabasews URL"))?;

        let now_ms = Utc::now().timestamp_millis();
        let zone_id = note.zone_id_json();
        let mut record = json!({
            "recordName": note.id,
            "recordType": "Note",
            "fields": {
                "TitleEncrypted": { "value": encode_base64_utf8(new_title), "type": "ENCRYPTED_BYTES" },
                "SnippetEncrypted": { "value": encode_base64_utf8(new_snippet), "type": "ENCRYPTED_BYTES" },
                "TextDataEncrypted": { "value": new_proto_b64, "type": "ENCRYPTED_BYTES" },
                "ModificationDate": { "value": now_ms, "type": "TIMESTAMP" }
            }
        });
        if let Some(ref tag) = note.record_change_tag {
            record["recordChangeTag"] = Value::String(tag.clone());
        }

        let payload = json!({
            "zoneID": zone_id,
            "operations": [{
                "operationType": "update",
                "record": record
            }]
        });

        let url = format!(
            "{}/database/1/com.apple.notes/production/{}/records/modify",
            ck_base.trim_end_matches('/'),
            note.db_name()
        );
        let resp = self.post_ck(&url, &payload, session)?;
        let rec = extract_modified_record(&resp)?;
        let mut updated = parse_note_record(
            rec,
            note.shared,
            note.zone_name.as_deref(),
            note.zone_owner.as_deref(),
        )
        .unwrap_or_else(|| note.clone());
        if updated.folder_name.is_none() {
            updated.folder_name = note.folder_name.clone();
        }
        Ok(updated)
    }

    /// Create (or update) a CloudKit share record for a private note and return its share URL.
    pub fn share_note(
        &self,
        session: &mut SessionFile,
        note: &NoteItem,
        public_read_write: bool,
    ) -> Result<Value> {
        if note.shared {
            bail!("note {} is already in the shared database", note.id);
        }
        if session.ckdatabasews_url.is_none() {
            self.validate(session)?;
        }
        let ck_base = session
            .ckdatabasews_url
            .clone()
            .ok_or_else(|| anyhow!("missing ckdatabasews URL"))?;

        let zone_id = note.zone_id_json();
        let share_name = format!("Share-{}", note.id);
        let perm = if public_read_write {
            "READ_WRITE"
        } else {
            "READ_ONLY"
        };

        let mut note_rec = json!({
            "recordName": note.id,
            "recordType": "Note",
            "share": { "recordName": share_name, "zoneID": zone_id }
        });
        if let Some(ref tag) = note.record_change_tag {
            note_rec["recordChangeTag"] = Value::String(tag.clone());
        }

        let payload = json!({
            "zoneID": zone_id,
            "operations": [
                {
                    "operationType": "create",
                    "record": {
                        "recordName": share_name,
                        "recordType": "cloudkit.share",
                        "publicPermission": perm,
                        "fields": {
                            "cloudkit.title": { "value": note.title, "type": "STRING" }
                        }
                    }
                },
                {
                    "operationType": "update",
                    "record": note_rec
                }
            ]
        });

        let url = format!(
            "{}/database/1/com.apple.notes/production/private/records/modify",
            ck_base.trim_end_matches('/')
        );
        let resp = self.post_ck(&url, &payload, session)?;
        let records = resp
            .get("records")
            .and_then(Value::as_array)
            .ok_or_else(|| anyhow!("missing records array in CloudKit share response"))?;

        for rec in records {
            if let Some(err_code) = rec.get("serverErrorCode").and_then(Value::as_str) {
                let reason = rec
                    .get("reason")
                    .and_then(Value::as_str)
                    .unwrap_or(err_code);
                bail!("CloudKit share failed ({err_code}): {reason}");
            }
            if rec.get("recordType").and_then(Value::as_str) == Some("cloudkit.share") {
                return Ok(json!({
                    "note_id": note.id,
                    "title": note.title,
                    "share_record": rec.get("recordName"),
                    "public_permission": perm,
                    "short_guid": rec.get("shortGUID"),
                    "url": rec.get("url"),
                }));
            }
        }
        bail!("CloudKit did not return a cloudkit.share record")
    }

    fn sync_database(
        &self,
        ck_base: &str,
        db: &str,
        shared: bool,
        session: &SessionFile,
        cache: &mut SyncCache,
    ) -> Result<()> {
        let db_base = format!(
            "{}/database/1/com.apple.notes/production/{}",
            ck_base.trim_end_matches('/'),
            db
        );

        let zones = self.list_zones(&db_base, session)?;
        for zone in zones {
            let zname = zone
                .pointer("/zoneID/zoneName")
                .and_then(Value::as_str)
                .unwrap_or("Notes")
                .to_string();
            let zowner = zone
                .pointer("/zoneID/ownerRecordName")
                .and_then(Value::as_str)
                .map(String::from);
            let token_key = format!("{db}:{zname}:{}", zowner.as_deref().unwrap_or("me"));

            let prev_token = cache.sync_tokens.get(&token_key).cloned();
            let (records, new_token) =
                self.fetch_zone_changes(&db_base, &zone, prev_token, session)?;

            for rec in records {
                let Some(rname) = rec.get("recordName").and_then(Value::as_str) else {
                    continue;
                };
                let deleted = rec.get("deleted").and_then(Value::as_bool).unwrap_or(false)
                    || rec.pointer("/fields/Deleted/value").and_then(Value::as_i64) == Some(1);
                if deleted {
                    cache.notes.remove(rname);
                    cache.folders.remove(rname);
                    continue;
                }
                let rtype = rec.get("recordType").and_then(Value::as_str).unwrap_or("");
                match rtype {
                    "Folder" => {
                        if let Some(folder) = parse_folder_record(&rec, shared) {
                            cache.folders.insert(folder.id.clone(), folder);
                        }
                    }
                    "Note" => {
                        if let Some(note) =
                            parse_note_record(&rec, shared, Some(&zname), zowner.as_deref())
                        {
                            cache.notes.insert(note.id.clone(), note);
                        }
                    }
                    _ => {}
                }
            }
            if let Some(tok) = new_token {
                cache.sync_tokens.insert(token_key, tok);
            }
        }
        Ok(())
    }

    fn post_ck(&self, url_str: &str, payload: &Value, session: &SessionFile) -> Result<Value> {
        let parsed = Url::parse(url_str).context("invalid CloudKit URL")?;
        let host = parsed.host_str().unwrap_or("ckdatabasews.icloud.com");
        let cookie_hdr = cookie_header_for_host(&session.cookies, host);

        let resp = self
            .http
            .post(url_str)
            .header(COOKIE, cookie_hdr)
            .header(ORIGIN, ICLOUD_ORIGIN)
            .header(REFERER, ICLOUD_REFERER)
            .header(USER_AGENT, DEFAULT_UA)
            .json(payload)
            .send()
            .with_context(|| format!("CloudKit request failed: {url_str}"))?;

        let status = resp.status();
        if status.as_u16() == 401 || status.as_u16() == 421 {
            bail!(
                "iCloud session expired (HTTP {}); run `apple-notes-web-cli auth cookies cookies.txt` to sign in again",
                status.as_u16()
            );
        }
        if !status.is_success() {
            let err_body = resp.text().unwrap_or_default();
            let reason = serde_json::from_str::<Value>(&err_body)
                .ok()
                .and_then(|v| v.get("reason").and_then(Value::as_str).map(String::from))
                .unwrap_or_else(|| err_body.chars().take(160).collect());
            bail!(
                "CloudKit request returned HTTP {}{}",
                status.as_u16(),
                if reason.is_empty() {
                    String::new()
                } else {
                    format!(": {reason}")
                }
            );
        }
        resp.json().context("CloudKit response was not valid JSON")
    }

    fn list_zones(&self, db_base: &str, session: &SessionFile) -> Result<Vec<Value>> {
        let url = format!("{db_base}/zones/list");
        let body = self.post_ck(&url, &json!({}), session)?;
        let zones: Vec<Value> = body
            .get("zones")
            .and_then(Value::as_array)
            .cloned()
            .unwrap_or_default()
            .into_iter()
            .filter(|z| {
                z.pointer("/zoneID/zoneName")
                    .and_then(Value::as_str)
                    .map(|n| n == "Notes")
                    .unwrap_or(false)
            })
            .collect();
        if zones.is_empty() && db_base.ends_with("/private") {
            return Ok(vec![json!({"zoneID": {"zoneName": "Notes"}})]);
        }
        Ok(zones)
    }

    fn fetch_zone_changes(
        &self,
        db_base: &str,
        zone: &Value,
        initial_sync_token: Option<String>,
        session: &SessionFile,
    ) -> Result<(Vec<Value>, Option<String>)> {
        let zone_id = zone
            .get("zoneID")
            .cloned()
            .unwrap_or_else(|| json!({"zoneName": "Notes"}));
        let url = format!("{db_base}/records/changes");

        let mut all_records = Vec::new();
        let mut sync_token = initial_sync_token;

        for _ in 0..MAX_CHANGE_PAGES {
            let mut req = json!({
                "zoneID": zone_id,
                "resultsLimit": 200,
            });
            if let Some(ref tok) = sync_token {
                req["syncToken"] = Value::String(tok.clone());
            }
            let body = self.post_ck(&url, &req, session)?;
            if let Some(recs) = body.get("records").and_then(Value::as_array) {
                all_records.extend(recs.iter().cloned());
            }
            let more = body
                .get("moreComing")
                .and_then(Value::as_bool)
                .unwrap_or(false);
            if let Some(tok) = body.get("syncToken").and_then(Value::as_str) {
                sync_token = Some(tok.to_string());
            }
            if !more {
                break;
            }
        }

        Ok((all_records, sync_token))
    }
}

fn extract_modified_record(resp: &Value) -> Result<&Value> {
    let rec = resp
        .get("records")
        .and_then(Value::as_array)
        .and_then(|a| a.first())
        .ok_or_else(|| anyhow!("missing records array in CloudKit modify response"))?;
    if let Some(err_code) = rec.get("serverErrorCode").and_then(Value::as_str) {
        let reason = rec
            .get("reason")
            .and_then(Value::as_str)
            .unwrap_or(err_code);
        bail!("CloudKit modify failed ({err_code}): {reason}");
    }
    Ok(rec)
}

pub fn derive_snippet(lines: &[NoteLine]) -> String {
    lines
        .iter()
        .skip(1)
        .map(|l| l.text.trim())
        .filter(|t| !t.is_empty())
        .take(2)
        .collect::<Vec<_>>()
        .join(" / ")
}

fn new_uuid_upper() -> String {
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_nanos())
        .unwrap_or(0);
    let pid = u64::from(std::process::id());
    let hi = (nanos as u64) ^ pid.wrapping_mul(0x9E37_79B9_7F4A_7C15);
    let lo = ((nanos >> 64) as u64) ^ hi.rotate_left(17).wrapping_mul(0xBF58_476D_1CE4_E5B9);
    let mut b = [0u8; 16];
    b[..8].copy_from_slice(&hi.to_be_bytes());
    b[8..].copy_from_slice(&lo.to_be_bytes());
    b[6] = (b[6] & 0x0f) | 0x40;
    b[8] = (b[8] & 0x3f) | 0x80;
    format!(
        "{:02X}{:02X}{:02X}{:02X}-{:02X}{:02X}-{:02X}{:02X}-{:02X}{:02X}-{:02X}{:02X}{:02X}{:02X}{:02X}{:02X}",
        b[0], b[1], b[2], b[3], b[4], b[5], b[6], b[7], b[8], b[9], b[10], b[11], b[12], b[13], b[14], b[15]
    )
}

fn field_str(fields: &Value, key: &str) -> Option<String> {
    let val = fields.get(key)?.get("value")?;
    val.as_str().map(String::from)
}

fn field_decoded_text(fields: &Value, encrypted_key: &str, plain_key: &str) -> Option<String> {
    if let Some(enc) = field_str(fields, encrypted_key) {
        if let Some(decoded) = decode_base64_utf8(&enc) {
            return Some(decoded);
        }
    }
    field_str(fields, plain_key)
}

fn format_ms(ms: Option<i64>) -> (Option<String>, Option<String>, i64) {
    let Some(ms) = ms else {
        return (None, None, 0);
    };
    let Some(dt_utc) = DateTime::<Utc>::from_timestamp_millis(ms) else {
        return (None, None, ms);
    };
    let et = dt_utc.with_timezone(&New_York);
    (
        Some(dt_utc.to_rfc3339()),
        Some(et.format("%Y-%m-%d %I:%M %p %Z").to_string()),
        ms,
    )
}

fn parse_folder_record(rec: &Value, shared: bool) -> Option<NoteFolder> {
    let id = rec.get("recordName")?.as_str()?.to_string();
    let fields = rec.get("fields").unwrap_or(&Value::Null);
    if fields
        .get("Deleted")
        .and_then(|v| v.get("value"))
        .and_then(Value::as_i64)
        == Some(1)
    {
        return None;
    }
    let name = field_decoded_text(fields, "TitleEncrypted", "Title")
        .unwrap_or_else(|| "(Untitled Folder)".to_string());
    let parent_id = fields
        .pointer("/Parent/value/recordName")
        .and_then(Value::as_str)
        .map(String::from);
    let mod_ms = rec.pointer("/modified/timestamp").and_then(Value::as_i64);
    let (modified_at, modified_at_et, _) = format_ms(mod_ms);
    Some(NoteFolder {
        id,
        name,
        shared,
        parent_id,
        modified_at,
        modified_at_et,
    })
}

fn parse_note_record(
    rec: &Value,
    shared: bool,
    zone_name: Option<&str>,
    zone_owner: Option<&str>,
) -> Option<NoteItem> {
    let id = rec.get("recordName")?.as_str()?.to_string();
    let fields = rec.get("fields").unwrap_or(&Value::Null);
    if fields
        .get("Deleted")
        .and_then(|v| v.get("value"))
        .and_then(Value::as_i64)
        == Some(1)
    {
        return None;
    }

    let locked = fields
        .get("IsPasswordProtected")
        .and_then(|v| v.get("value"))
        .and_then(Value::as_i64)
        .unwrap_or(0)
        != 0;
    let pinned = fields
        .get("IsPinned")
        .and_then(|v| v.get("value"))
        .and_then(Value::as_i64)
        .unwrap_or(0)
        != 0;

    let raw_text_data_b64 = if locked {
        None
    } else {
        field_str(fields, "TextDataEncrypted").or_else(|| field_str(fields, "TextData"))
    };

    let decoded = raw_text_data_b64.as_deref().and_then(decode_note_full);

    let body = decoded.as_ref().map(|d| d.text.clone());
    let lines = decoded.map(|d| d.lines).unwrap_or_default();

    let mut title = field_decoded_text(fields, "TitleEncrypted", "Title").unwrap_or_default();
    let mut snippet = field_decoded_text(fields, "SnippetEncrypted", "Snippet").unwrap_or_default();

    if !lines.is_empty() {
        if title.is_empty() {
            title = lines[0].text.trim().to_string();
        }
        if snippet.is_empty() {
            snippet = derive_snippet(&lines);
        }
    }
    if title.is_empty() {
        title = if locked {
            "(Locked Note)".to_string()
        } else {
            "(Untitled Note)".to_string()
        };
    }

    let folder_id = fields
        .pointer("/Folders/value/0/recordName")
        .or_else(|| fields.pointer("/Folder/value/recordName"))
        .and_then(Value::as_str)
        .map(String::from);

    let created_ms = fields
        .pointer("/CreationDate/value")
        .and_then(Value::as_i64)
        .or_else(|| rec.pointer("/created/timestamp").and_then(Value::as_i64));
    let mod_ms = fields
        .pointer("/ModificationDate/value")
        .and_then(Value::as_i64)
        .or_else(|| rec.pointer("/modified/timestamp").and_then(Value::as_i64));
    let (created_at, _, _) = format_ms(created_ms);
    let (modified_at, modified_at_et, sort_ms) = format_ms(mod_ms);

    let record_change_tag = rec
        .get("recordChangeTag")
        .and_then(Value::as_str)
        .map(String::from);

    Some(NoteItem {
        id,
        title,
        snippet,
        body,
        lines,
        folder_id,
        folder_name: None,
        shared,
        pinned,
        locked,
        created_at,
        modified_at,
        modified_at_et,
        modified_ms: sort_ms,
        record_change_tag,
        zone_name: zone_name.map(String::from),
        zone_owner: zone_owner.map(String::from),
        raw_text_data_b64,
    })
}
