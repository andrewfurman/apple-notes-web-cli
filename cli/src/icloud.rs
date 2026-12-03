//! iCloud web session validation and CloudKit (`com.apple.notes`) client.
//! Strictly read-only: never modifies, creates, or deletes notes.

use crate::cookies::{apply_set_cookies, cookie_header_for_host};
use crate::proto::{decode_base64_utf8, decode_note_text_data};
use crate::session::SessionFile;
use anyhow::{anyhow, bail, Context, Result};
use chrono::{DateTime, Utc};
use chrono_tz::America::New_York;
use reqwest::blocking::Client;
use reqwest::header::{COOKIE, ORIGIN, REFERER, SET_COOKIE, USER_AGENT};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::collections::HashMap;
use std::time::Duration;
use url::Url;

pub const DEFAULT_SETUP_URL: &str = "https://setup.icloud.com";
const ICLOUD_ORIGIN: &str = "https://www.icloud.com";
const ICLOUD_REFERER: &str = "https://www.icloud.com/";
const DEFAULT_UA: &str = "Mozilla/5.0 (Macintosh; Intel Mac OS X 10_15_7) AppleWebKit/605.1.15 (KHTML, like Gecko) Version/18.0 Safari/605.1.15";
const MAX_CHANGE_PAGES: usize = 25;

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
    pub folder_id: Option<String>,
    pub folder_name: Option<String>,
    pub shared: bool,
    pub pinned: bool,
    pub locked: bool,
    pub created_at: Option<String>,
    pub modified_at: Option<String>,
    pub modified_at_et: Option<String>,
    #[serde(skip)]
    pub modified_ms: i64,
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

    /// Validate the saved web session against `setup.icloud.com/setup/ws/1/validate`,
    /// updating `session` with any rotated cookies and the discovered `ckdatabasews` URL.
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

    /// Fetch all folders and notes from the user's private (and optionally shared) CloudKit Notes databases.
    pub fn fetch_all(
        &self,
        session: &mut SessionFile,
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

        let mut folders: Vec<NoteFolder> = Vec::new();
        let mut notes: Vec<NoteItem> = Vec::new();

        if include_private {
            let (f, n) = self.fetch_database(&ck_base, "private", false, session)?;
            folders.extend(f);
            notes.extend(n);
        }
        if include_shared {
            match self.fetch_database(&ck_base, "shared", true, session) {
                Ok((f, n)) => {
                    folders.extend(f);
                    notes.extend(n);
                }
                Err(_) if include_private => {
                    // Shared database may be empty or unavailable if no notes are shared; don't fail private reads
                }
                Err(e) => return Err(e),
            }
        }

        // Resolve folder names onto notes
        let folder_map: HashMap<String, String> = folders
            .iter()
            .map(|f| (f.id.clone(), f.name.clone()))
            .collect();
        for note in &mut notes {
            if let Some(ref fid) = note.folder_id {
                if let Some(fname) = folder_map.get(fid) {
                    note.folder_name = Some(fname.clone());
                }
            }
        }

        // Sort newest-modified first
        notes.sort_by_key(|b| std::cmp::Reverse(b.modified_ms));
        folders.sort_by_key(|a| a.name.to_lowercase());

        Ok((folders, notes))
    }

    fn fetch_database(
        &self,
        ck_base: &str,
        db: &str,
        shared: bool,
        session: &SessionFile,
    ) -> Result<(Vec<NoteFolder>, Vec<NoteItem>)> {
        let db_base = format!(
            "{}/database/1/com.apple.notes/production/{}",
            ck_base.trim_end_matches('/'),
            db
        );

        let zones = self.list_zones(&db_base, session)?;
        let mut folders = Vec::new();
        let mut notes = Vec::new();

        for zone in zones {
            let records = self.fetch_zone_records(&db_base, &zone, session)?;
            for rec in records {
                if rec.get("deleted").and_then(Value::as_bool).unwrap_or(false) {
                    continue;
                }
                let rtype = rec.get("recordType").and_then(Value::as_str).unwrap_or("");
                match rtype {
                    "Folder" => {
                        if let Some(folder) = parse_folder_record(&rec, shared) {
                            folders.push(folder);
                        }
                    }
                    "Note" => {
                        if let Some(note) = parse_note_record(&rec, shared) {
                            notes.push(note);
                        }
                    }
                    _ => {}
                }
            }
        }

        Ok((folders, notes))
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
            bail!("CloudKit request returned HTTP {}", status.as_u16());
        }
        resp.json().context("CloudKit response was not valid JSON")
    }

    fn list_zones(&self, db_base: &str, session: &SessionFile) -> Result<Vec<Value>> {
        let url = format!("{db_base}/zones/list");
        let body = self.post_ck(&url, &json!({}), session)?;
        let zones = body
            .get("zones")
            .and_then(Value::as_array)
            .cloned()
            .unwrap_or_default();
        if zones.is_empty() && db_base.ends_with("/private") {
            return Ok(vec![json!({"zoneID": {"zoneName": "Notes"}})]);
        }
        Ok(zones)
    }

    fn fetch_zone_records(
        &self,
        db_base: &str,
        zone: &Value,
        session: &SessionFile,
    ) -> Result<Vec<Value>> {
        let zone_id = zone
            .get("zoneID")
            .cloned()
            .unwrap_or_else(|| json!({"zoneName": "Notes"}));
        let url = format!("{db_base}/records/changes");

        let mut all_records = Vec::new();
        let mut sync_token: Option<String> = None;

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
            sync_token = body
                .get("syncToken")
                .and_then(Value::as_str)
                .map(String::from);
            if !more || sync_token.is_none() {
                break;
            }
        }

        Ok(all_records)
    }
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

fn parse_note_record(rec: &Value, shared: bool) -> Option<NoteItem> {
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

    let body = if locked {
        None
    } else {
        field_str(fields, "TextDataEncrypted")
            .or_else(|| field_str(fields, "TextData"))
            .and_then(|b64| decode_note_text_data(&b64))
    };

    let mut title = field_decoded_text(fields, "TitleEncrypted", "Title").unwrap_or_default();
    let mut snippet = field_decoded_text(fields, "SnippetEncrypted", "Snippet").unwrap_or_default();

    if let Some(ref text) = body {
        let mut lines = text.lines().map(str::trim).filter(|l| !l.is_empty());
        if title.is_empty() {
            title = lines.next().unwrap_or("(Untitled Note)").to_string();
        } else {
            let _ = lines.next();
        }
        if snippet.is_empty() {
            snippet = lines.take(2).collect::<Vec<_>>().join(" / ");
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

    let created_ms = rec.pointer("/created/timestamp").and_then(Value::as_i64);
    let mod_ms = fields
        .pointer("/ModificationDate/value")
        .and_then(Value::as_i64)
        .or_else(|| rec.pointer("/modified/timestamp").and_then(Value::as_i64));
    let (created_at, _, _) = format_ms(created_ms);
    let (modified_at, modified_at_et, sort_ms) = format_ms(mod_ms);

    Some(NoteItem {
        id,
        title,
        snippet,
        body,
        folder_id,
        folder_name: None,
        shared,
        pinned,
        locked,
        created_at,
        modified_at,
        modified_at_et,
        modified_ms: sort_ms,
    })
}
