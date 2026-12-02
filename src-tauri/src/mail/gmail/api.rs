//! Thin Gmail REST client plus the JSON → domain-type mapping.

use base64::engine::{DecodePaddingMode, GeneralPurpose, GeneralPurposeConfig};
use base64::{alphabet, Engine};
use serde::Deserialize;
use serde_json::Value;

use crate::error::{AppError, Result};
use crate::mail::types::*;

const BASE: &str = "https://gmail.googleapis.com/gmail/v1/users/me";

// Gmail sometimes pads its URL-safe base64 and sometimes does not.
pub static B64: GeneralPurpose = GeneralPurpose::new(
    &alphabet::URL_SAFE,
    GeneralPurposeConfig::new().with_decode_padding_mode(DecodePaddingMode::Indifferent),
);

pub struct GmailApi {
    http: reqwest::Client,
    /// Next moment a request may start. Gmail allows 15,000 quota units per
    /// user per minute; spacing calls ~25 ms apart keeps bursts of 5-unit
    /// metadata fetches around 12,000/min with headroom for everything else.
    next_slot: tokio::sync::Mutex<tokio::time::Instant>,
}

const PACE: std::time::Duration = std::time::Duration::from_millis(25);
const RETRIES: u32 = 4;

fn is_rate_limited(status: u16, body: &str) -> bool {
    status == 429
        || (status == 403
            && (body.contains("rateLimitExceeded")
                || body.contains("userRateLimitExceeded")
                || body.contains("Quota exceeded")))
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Profile {
    pub email_address: String,
    pub history_id: String,
}

#[derive(Deserialize, Default)]
#[serde(rename_all = "camelCase")]
pub struct IdList {
    #[serde(default)]
    pub messages: Vec<IdRef>,
    pub next_page_token: Option<String>,
}

#[derive(Deserialize, Clone)]
#[serde(rename_all = "camelCase")]
pub struct IdRef {
    pub id: String,
}

#[derive(Deserialize, Default)]
#[serde(rename_all = "camelCase")]
pub struct HistoryPage {
    #[serde(default)]
    pub history: Vec<Value>,
    pub next_page_token: Option<String>,
    pub history_id: Option<String>,
}

pub enum ApiError {
    NotFound,
    Other(AppError),
}

impl GmailApi {
    pub fn new(http: reqwest::Client) -> Self {
        Self {
            http,
            next_slot: tokio::sync::Mutex::new(tokio::time::Instant::now()),
        }
    }

    async fn pace(&self) {
        let slot = {
            let mut next = self.next_slot.lock().await;
            let now = tokio::time::Instant::now();
            let slot = if *next > now { *next } else { now };
            *next = slot + PACE;
            slot
        };
        tokio::time::sleep_until(slot).await;
    }

    /// Sends a request, backing off and retrying when Gmail throttles.
    async fn send_with_retry(
        &self,
        build: impl Fn() -> reqwest::RequestBuilder,
    ) -> Result<(u16, String)> {
        let mut delay = std::time::Duration::from_secs(2);
        for attempt in 0..=RETRIES {
            self.pace().await;
            let res = build().send().await?;
            let status = res.status().as_u16();
            let body = res.text().await.unwrap_or_default();
            if is_rate_limited(status, &body) && attempt < RETRIES {
                tracing::warn!(attempt, ?delay, "gmail rate limited, backing off");
                tokio::time::sleep(delay).await;
                delay *= 2;
                continue;
            }
            return Ok((status, body));
        }
        unreachable!()
    }

    async fn get_json(&self, token: &str, path: &str, query: &[(&str, &str)]) -> Result<Value> {
        self.get_json_raw(token, path, query)
            .await
            .map_err(|e| match e {
                ApiError::NotFound => AppError::NotFound(path.to_string()),
                ApiError::Other(e) => e,
            })
    }

    async fn get_json_raw(
        &self,
        token: &str,
        path: &str,
        query: &[(&str, &str)],
    ) -> std::result::Result<Value, ApiError> {
        let url = format!("{BASE}/{path}");
        let (status, body) = self
            .send_with_retry(|| self.http.get(&url).bearer_auth(token).query(query))
            .await
            .map_err(ApiError::Other)?;
        match status {
            // 204 (e.g. an account with no filters) has no body at all.
            200..=299 if body.trim().is_empty() => Ok(Value::Null),
            200..=299 => serde_json::from_str(&body).map_err(|e| ApiError::Other(e.into())),
            404 => Err(ApiError::NotFound),
            status => Err(ApiError::Other(provider_error(status, &body))),
        }
    }

    async fn delete(&self, token: &str, path: &str) -> Result<()> {
        let url = format!("{BASE}/{path}");
        let (status, body) = self
            .send_with_retry(|| self.http.delete(&url).bearer_auth(token))
            .await?;
        if (200..300).contains(&status) {
            Ok(())
        } else {
            Err(provider_error(status, &body))
        }
    }

    async fn put_json(&self, token: &str, path: &str, body: &Value) -> Result<Value> {
        let url = format!("{BASE}/{path}");
        let (status, text) = self
            .send_with_retry(|| self.http.put(&url).bearer_auth(token).json(body))
            .await?;
        if (200..300).contains(&status) {
            Ok(serde_json::from_str(&text).unwrap_or(Value::Null))
        } else {
            Err(provider_error(status, &text))
        }
    }

    async fn post_json(&self, token: &str, path: &str, body: &Value) -> Result<Value> {
        let url = format!("{BASE}/{path}");
        let (status, text) = self
            .send_with_retry(|| self.http.post(&url).bearer_auth(token).json(body))
            .await?;
        if (200..300).contains(&status) {
            Ok(serde_json::from_str(&text).unwrap_or(Value::Null))
        } else {
            Err(provider_error(status, &text))
        }
    }

    pub async fn profile(&self, token: &str) -> Result<Profile> {
        Ok(serde_json::from_value(self.get_json(token, "profile", &[]).await?)?)
    }

    pub async fn list_ids(
        &self,
        token: &str,
        query: Option<&str>,
        max: u32,
        page_token: Option<&str>,
    ) -> Result<IdList> {
        self.list_ids_in(token, None, query, max, page_token).await
    }

    pub async fn list_ids_in(
        &self,
        token: &str,
        label_id: Option<&str>,
        query: Option<&str>,
        max: u32,
        page_token: Option<&str>,
    ) -> Result<IdList> {
        let labels: Vec<&str> = label_id.into_iter().collect();
        self.list_ids_labels(token, &labels, query, max, page_token).await
    }

    /// `labels` are ANDed, as Gmail does with repeated `labelIds`.
    pub async fn list_ids_labels(
        &self,
        token: &str,
        labels: &[&str],
        query: Option<&str>,
        max: u32,
        page_token: Option<&str>,
    ) -> Result<IdList> {
        let max = max.to_string();
        let mut q = vec![("maxResults", max.as_str())];
        for l in labels {
            q.push(("labelIds", l));
        }
        // Trash and spam are hidden by default; when the user opens
        // Trash itself they must be included.
        if labels.iter().any(|l| *l == "TRASH" || *l == "SPAM") {
            q.push(("includeSpamTrash", "true"));
        }
        if let Some(query) = query {
            q.push(("q", query));
        }
        if let Some(pt) = page_token {
            q.push(("pageToken", pt));
        }
        Ok(serde_json::from_value(self.get_json(token, "messages", &q).await?)?)
    }

    /// Gmail's own count for a search; an estimate, like the web UI shows.
    pub async fn estimate(&self, token: &str, labels: &[&str], query: Option<&str>) -> Result<u64> {
        let mut q = vec![("maxResults", "1")];
        for l in labels {
            q.push(("labelIds", l));
        }
        if labels.iter().any(|l| *l == "TRASH" || *l == "SPAM") {
            q.push(("includeSpamTrash", "true"));
        }
        if let Some(query) = query {
            q.push(("q", query));
        }
        let v = self.get_json(token, "messages", &q).await?;
        Ok(v["resultSizeEstimate"].as_u64().unwrap_or(0))
    }

    pub async fn list_labels(&self, token: &str) -> Result<Vec<RemoteLabel>> {
        let v = self.get_json(token, "labels", &[]).await?;
        let mut out = Vec::new();
        for l in v["labels"].as_array().into_iter().flatten() {
            let id = l["id"].as_str().unwrap_or_default().to_string();
            let name = l["name"].as_str().unwrap_or_default().to_string();
            let kind = l["type"].as_str().unwrap_or("user").to_string();
            // Categories are system labels but Gmail names them
            // "CATEGORY_SOCIAL"; give them the tab names users know.
            let name = match id.as_str() {
                "CATEGORY_PERSONAL" => "Primary".into(),
                "CATEGORY_SOCIAL" => "Social".into(),
                "CATEGORY_PROMOTIONS" => "Promotions".into(),
                "CATEGORY_UPDATES" => "Updates".into(),
                "CATEGORY_FORUMS" => "Forums".into(),
                _ => name,
            };
            let visible = l["labelListVisibility"]
                .as_str()
                .map_or(true, |v| v != "labelHide");
            out.push(RemoteLabel {
                remote_id: id,
                name,
                kind,
                bg_color: l["color"]["backgroundColor"].as_str().map(str::to_string),
                fg_color: l["color"]["textColor"].as_str().map(str::to_string),
                visible,
            });
        }
        Ok(out)
    }

    pub async fn list_filters(&self, token: &str) -> Result<Vec<MailFilter>> {
        let v = self.get_json(token, "settings/filters", &[]).await?;
        Ok(v["filter"]
            .as_array()
            .into_iter()
            .flatten()
            .map(parse_filter)
            .collect())
    }

    pub async fn create_label(&self, token: &str, name: &str) -> Result<RemoteLabel> {
        let body = serde_json::json!({
            "name": name,
            "labelListVisibility": "labelShow",
            "messageListVisibility": "show",
        });
        let v = self.post_json(token, "labels", &body).await?;
        Ok(RemoteLabel {
            remote_id: v["id"].as_str().unwrap_or_default().to_string(),
            name: v["name"].as_str().unwrap_or(name).to_string(),
            kind: "user".into(),
            bg_color: None,
            fg_color: None,
            visible: true,
        })
    }

    pub async fn create_filter(&self, token: &str, f: &NewFilter) -> Result<MailFilter> {
        let mut criteria = serde_json::Map::new();
        for (key, val) in [
            ("from", &f.from),
            ("to", &f.to),
            ("subject", &f.subject),
            ("query", &f.has_words),
            ("negatedQuery", &f.not_words),
        ] {
            if !val.trim().is_empty() {
                criteria.insert(key.into(), Value::String(val.trim().into()));
            }
        }
        if f.has_attachment {
            criteria.insert("hasAttachment".into(), Value::Bool(true));
        }
        if criteria.is_empty() {
            return Err(AppError::Other("a filter needs at least one condition".into()));
        }
        let (add, remove) = f.label_changes();
        if add.is_empty() && remove.is_empty() {
            return Err(AppError::Other("a filter needs at least one action".into()));
        }
        let body = serde_json::json!({
            "criteria": criteria,
            "action": { "addLabelIds": add, "removeLabelIds": remove },
        });
        let v = self.post_json(token, "settings/filters", &body).await?;
        Ok(parse_filter(&v))
    }

    pub async fn delete_filter(&self, token: &str, id: &str) -> Result<()> {
        self.delete(token, &format!("settings/filters/{id}")).await
    }

    /// One request per 1000 ids.
    pub async fn batch_modify(&self, token: &str, ids: &[String], add: &[String], remove: &[String]) -> Result<()> {
        for chunk in ids.chunks(1000) {
            let body = serde_json::json!({
                "ids": chunk,
                "addLabelIds": add,
                "removeLabelIds": remove,
            });
            self.post_json(token, "messages/batchModify", &body).await?;
        }
        Ok(())
    }

    pub async fn save_draft(&self, token: &str, raw: &[u8], thread_id: Option<&str>, draft_id: Option<&str>) -> Result<String> {
        let mut message = serde_json::json!({ "raw": B64.encode(raw) });
        if let Some(t) = thread_id {
            message["threadId"] = Value::String(t.to_string());
        }
        let body = serde_json::json!({ "message": message });
        let v = match draft_id {
            Some(id) => self.put_json(token, &format!("drafts/{id}"), &body).await?,
            None => self.post_json(token, "drafts", &body).await?,
        };
        v["id"]
            .as_str()
            .map(str::to_string)
            .ok_or_else(|| AppError::Provider("draft response had no id".into()))
    }

    pub async fn delete_draft(&self, token: &str, draft_id: &str) -> Result<()> {
        self.delete(token, &format!("drafts/{draft_id}")).await
    }

    /// Gmail has no "draft by message id" lookup; scan the (small) draft list.
    pub async fn find_draft(&self, token: &str, message_id: &str) -> Result<Option<String>> {
        let mut page: Option<String> = None;
        loop {
            let mut q = vec![("maxResults", "100")];
            if let Some(p) = &page {
                q.push(("pageToken", p.as_str()));
            }
            let v = self.get_json(token, "drafts", &q).await?;
            for d in v["drafts"].as_array().into_iter().flatten() {
                if d["message"]["id"].as_str() == Some(message_id) {
                    return Ok(d["id"].as_str().map(str::to_string));
                }
            }
            match v["nextPageToken"].as_str() {
                Some(t) => page = Some(t.to_string()),
                None => return Ok(None),
            }
        }
    }

    pub async fn get_draft(&self, token: &str, draft_id: &str) -> Result<DraftContent> {
        let v = self
            .get_json(token, &format!("drafts/{draft_id}"), &[("format", "full")])
            .await?;
        let msg = &v["message"];
        let payload = &msg["payload"];
        let body = parse_body(msg);
        let list = |name: &str| -> Vec<String> {
            header(payload, name)
                .map(crate::mail::compose::split_addresses)
                .unwrap_or_default()
        };
        let body_text = body
            .text
            .clone()
            .or_else(|| body.html.as_deref().map(crate::mail::sanitize::html_to_text))
            .unwrap_or_default();
        let body_html = body.html.as_deref().and_then(crate::mail::compose::own_html_part);
        Ok(DraftContent {
            draft_id: draft_id.to_string(),
            to: list("To"),
            cc: list("Cc"),
            bcc: list("Bcc"),
            subject: header(payload, "Subject").unwrap_or_default().to_string(),
            body_text,
            body_html,
            thread_id: msg["threadId"].as_str().map(str::to_string),
            in_reply_to: header(payload, "In-Reply-To").map(str::to_string),
            references: header(payload, "References").map(str::to_string),
            files: Vec::new(),
        })
    }

    pub async fn modify_thread(&self, token: &str, thread_id: &str, add: &[String], remove: &[String]) -> Result<()> {
        let body = serde_json::json!({ "addLabelIds": add, "removeLabelIds": remove });
        self.post_json(token, &format!("threads/{thread_id}/modify"), &body)
            .await?;
        Ok(())
    }

    /// Metadata only: headers, labels, snippet. Returns `None` when the
    /// message no longer exists (deleted between list and get).
    pub async fn get_metadata(&self, token: &str, id: &str) -> Result<Option<RemoteMessage>> {
        let q = [
            ("format", "metadata"),
            ("metadataHeaders", "From"),
            ("metadataHeaders", "To"),
            ("metadataHeaders", "Cc"),
            ("metadataHeaders", "Subject"),
            ("metadataHeaders", "Message-ID"),
            ("metadataHeaders", "References"),
            ("metadataHeaders", "List-Unsubscribe"),
            ("metadataHeaders", "List-Unsubscribe-Post"),
        ];
        match self.get_json_raw(token, &format!("messages/{id}"), &q).await {
            Ok(v) => Ok(Some(parse_metadata(&v))),
            Err(ApiError::NotFound) => Ok(None),
            Err(ApiError::Other(e)) => Err(e),
        }
    }

    pub async fn get_full(&self, token: &str, id: &str) -> Result<RemoteBody> {
        let v = self
            .get_json(token, &format!("messages/{id}"), &[("format", "full")])
            .await?;
        let (mut body, deferred) = parse_body_parts(&v);
        for d in deferred {
            let bytes = self.get_attachment(token, id, &d.attachment_id).await?;
            let text = decode_text(&bytes, d.charset.as_deref());
            let slot = if d.html { &mut body.html } else { &mut body.text };
            slot.get_or_insert_with(String::new).push_str(&text);
        }
        Ok(body)
    }

    pub async fn get_attachment(&self, token: &str, msg_id: &str, att_id: &str) -> Result<Vec<u8>> {
        if let Some(part_id) = att_id.strip_prefix(PART_PREFIX) {
            let v = self
                .get_json(token, &format!("messages/{msg_id}"), &[("format", "full")])
                .await?;
            return inline_part_bytes(&v, part_id)
                .ok_or_else(|| AppError::NotFound(format!("part {part_id} of message {msg_id}")));
        }
        let v = self
            .get_json(token, &format!("messages/{msg_id}/attachments/{att_id}"), &[])
            .await?;
        let data = v["data"].as_str().unwrap_or_default();
        B64.decode(data)
            .map_err(|e| AppError::Provider(format!("bad attachment encoding: {e}")))
    }

    pub async fn history(
        &self,
        token: &str,
        start: &str,
        page_token: Option<&str>,
    ) -> std::result::Result<HistoryPage, ApiError> {
        let mut q = vec![
            ("startHistoryId", start),
            ("maxResults", "500"),
            ("historyTypes", "messageAdded"),
            ("historyTypes", "messageDeleted"),
            ("historyTypes", "labelAdded"),
            ("historyTypes", "labelRemoved"),
        ];
        if let Some(pt) = page_token {
            q.push(("pageToken", pt));
        }
        let v = self.get_json_raw(token, "history", &q).await?;
        serde_json::from_value(v).map_err(|e| ApiError::Other(e.into()))
    }

    pub async fn send(&self, token: &str, raw: &[u8], thread_id: Option<&str>) -> Result<()> {
        let mut body = serde_json::json!({ "raw": B64.encode(raw) });
        if let Some(t) = thread_id {
            body["threadId"] = Value::String(t.to_string());
        }
        self.post_json(token, "messages/send", &body).await?;
        Ok(())
    }

    pub async fn modify_labels(
        &self,
        token: &str,
        id: &str,
        add: &[&str],
        remove: &[&str],
    ) -> Result<()> {
        let body = serde_json::json!({ "addLabelIds": add, "removeLabelIds": remove });
        self.post_json(token, &format!("messages/{id}/modify"), &body)
            .await?;
        Ok(())
    }

    pub async fn trash(&self, token: &str, id: &str) -> Result<()> {
        self.post_json(token, &format!("messages/{id}/trash"), &Value::Null)
            .await?;
        Ok(())
    }
}

fn parse_filter(f: &Value) -> MailFilter {
    let c = &f["criteria"];
    let mut criteria = Vec::new();
    for (key, label) in [
        ("from", "from"),
        ("to", "to"),
        ("subject", "subject"),
        ("query", "has the words"),
        ("negatedQuery", "doesn't have"),
    ] {
        if let Some(val) = c[key].as_str() {
            criteria.push((label.to_string(), val.to_string()));
        }
    }
    if c["hasAttachment"].as_bool() == Some(true) {
        criteria.push(("has attachment".into(), "yes".into()));
    }
    if let Some(sz) = c["size"].as_i64() {
        let cmp = c["sizeComparison"].as_str().unwrap_or("larger");
        criteria.push((format!("size {cmp} than"), format!("{sz} bytes")));
    }
    let a = &f["action"];
    let strings = |v: &Value| -> Vec<String> {
        v.as_array()
            .map(|a| a.iter().filter_map(|x| x.as_str().map(str::to_string)).collect())
            .unwrap_or_default()
    };
    MailFilter {
        id: f["id"].as_str().unwrap_or_default().to_string(),
        criteria,
        add_labels: strings(&a["addLabelIds"]),
        remove_labels: strings(&a["removeLabelIds"]),
        forward: a["forward"].as_str().map(str::to_string),
        add_label_ids: strings(&a["addLabelIds"]),
        remove_label_ids: strings(&a["removeLabelIds"]),
    }
}

fn provider_error(status: u16, body: &str) -> AppError {
    let msg = serde_json::from_str::<Value>(body)
        .ok()
        .and_then(|v| v["error"]["message"].as_str().map(str::to_string))
        .unwrap_or_else(|| body.chars().take(300).collect());
    match status {
        401 => AppError::Auth(format!("Gmail rejected the token: {msg}")),
        _ if is_rate_limited(status, body) => AppError::Provider(
            "Gmail is rate-limiting this account for a moment; the next sync will catch up.".into(),
        ),
        _ => AppError::Provider(format!("Gmail HTTP {status}: {msg}")),
    }
}

// ---- JSON mapping ---------------------------------------------------------

fn strip_angle_brackets(s: &str) -> String {
    s.trim().trim_start_matches('<').trim_end_matches('>').to_string()
}

fn header<'a>(payload: &'a Value, name: &str) -> Option<&'a str> {
    payload["headers"]
        .as_array()?
        .iter()
        .find(|h| h["name"].as_str().map_or(false, |n| n.eq_ignore_ascii_case(name)))
        .and_then(|h| h["value"].as_str())
}

/// "Display Name <addr@host>" → (name, addr). Falls back to using the
/// address as the name when there is none.
pub fn split_mailbox(s: &str) -> (String, String) {
    let s = s.trim();
    match (s.find('<'), s.rfind('>')) {
        (Some(a), Some(b)) if b > a => {
            let addr = s[a + 1..b].trim().to_string();
            let name = s[..a].trim().trim_matches('"').trim().to_string();
            if name.is_empty() {
                (addr.clone(), addr)
            } else {
                (name, addr)
            }
        }
        _ => (s.to_string(), s.to_string()),
    }
}

pub fn parse_metadata(v: &Value) -> RemoteMessage {
    let payload = &v["payload"];
    let labels: Vec<String> = v["labelIds"]
        .as_array()
        .map(|a| a.iter().filter_map(|l| l.as_str().map(str::to_string)).collect())
        .unwrap_or_default();
    let (from_name, from_addr) = split_mailbox(header(payload, "From").unwrap_or_default());
    RemoteMessage {
        remote_id: v["id"].as_str().unwrap_or_default().to_string(),
        thread_id: v["threadId"].as_str().map(str::to_string),
        subject: header(payload, "Subject").unwrap_or_default().to_string(),
        from_name,
        from_addr,
        to_addrs: header(payload, "To").unwrap_or_default().to_string(),
        cc_addrs: header(payload, "Cc").unwrap_or_default().to_string(),
        snippet: clean_snippet(v["snippet"].as_str().unwrap_or_default()),
        date: v["internalDate"]
            .as_str()
            .and_then(|d| d.parse().ok())
            .unwrap_or(0),
        is_read: !labels.iter().any(|l| l == "UNREAD"),
        is_starred: labels.iter().any(|l| l == "STARRED"),
        has_attachments: false,
        message_id_hdr: header(payload, "Message-ID").map(str::to_string),
        references_hdr: header(payload, "References").map(str::to_string),
        list_unsubscribe: header(payload, "List-Unsubscribe").map(str::to_string),
        list_unsubscribe_post: header(payload, "List-Unsubscribe-Post").map(str::to_string),
        labels,
    }
}

pub fn parse_body(v: &Value) -> RemoteBody {
    parse_body_parts(v).0
}

/// A text body part Gmail did not inline: its bytes have to be fetched
/// like an attachment.
pub struct DeferredText {
    pub attachment_id: String,
    pub html: bool,
    pub charset: Option<String>,
}

/// The body plus any text parts that still need fetching.
pub fn parse_body_parts(v: &Value) -> (RemoteBody, Vec<DeferredText>) {
    let mut out = RemoteBody::default();
    let mut deferred = Vec::new();
    walk_part(&v["payload"], &mut out, &mut deferred);
    (out, deferred)
}

/// Prefix for attachment ids that point at a part whose bytes Gmail sent
/// inline (small attachments have no attachmentId).
pub const PART_PREFIX: &str = "part:";

fn charset_of(part: &Value) -> Option<String> {
    let ct = header(part, "Content-Type")?;
    ct.split(';').skip(1).find_map(|p| {
        let (k, v) = p.split_once('=')?;
        k.trim()
            .eq_ignore_ascii_case("charset")
            .then(|| v.trim().trim_matches('"').to_string())
    })
}

/// Gmail hands back the part's bytes in whatever charset the sender used.
pub fn decode_text(bytes: &[u8], charset: Option<&str>) -> String {
    let enc = charset
        .and_then(|c| encoding_rs::Encoding::for_label(c.as_bytes()))
        .unwrap_or(encoding_rs::UTF_8);
    enc.decode(bytes).0.into_owned()
}

fn is_attachment_disposition(part: &Value) -> bool {
    header(part, "Content-Disposition")
        .map_or(false, |d| d.trim_start().to_ascii_lowercase().starts_with("attachment"))
}

fn fallback_name(mime: &str) -> String {
    match mime {
        "text/calendar" => "invite.ics".into(),
        "message/rfc822" => "message.eml".into(),
        _ => mime_guess::get_mime_extensions_str(mime)
            .and_then(|e| e.first())
            .map_or_else(|| "attachment".into(), |e| format!("attachment.{e}")),
    }
}

fn walk_part(part: &Value, out: &mut RemoteBody, deferred: &mut Vec<DeferredText>) {
    let mime = part["mimeType"].as_str().unwrap_or_default().to_ascii_lowercase();
    let filename = part["filename"].as_str().unwrap_or_default();
    let body = &part["body"];
    let data = body["data"].as_str();
    let att_id = body["attachmentId"].as_str();

    let is_text_body = filename.is_empty()
        && (mime == "text/html" || mime == "text/plain")
        && !is_attachment_disposition(part);

    if is_text_body {
        if let Some(data) = data {
            let bytes = B64.decode(data).unwrap_or_default();
            let text = decode_text(&bytes, charset_of(part).as_deref());
            let slot = if mime == "text/html" { &mut out.html } else { &mut out.text };
            slot.get_or_insert_with(String::new).push_str(&text);
        } else if let Some(id) = att_id {
            // Very large bodies come back by reference only.
            deferred.push(DeferredText {
                attachment_id: id.to_string(),
                html: mime == "text/html",
                charset: charset_of(part),
            });
        }
    } else if !mime.starts_with("multipart/")
        && (data.is_some() || att_id.is_some())
        && (!filename.is_empty()
            || header(part, "Content-ID").is_some()
            || is_attachment_disposition(part)
            || !mime.starts_with("text/"))
    {
        // Inline images sometimes come without a filename; the Content-ID is
        // what the HTML refers to them by. Small parts arrive inline with no
        // attachmentId, so they are found again later by part id.
        let remote_id = match (att_id, part["partId"].as_str()) {
            (Some(id), _) => Some(id.to_string()),
            (None, Some(pid)) => Some(format!("{PART_PREFIX}{pid}")),
            (None, None) => None,
        };
        if let Some(remote_id) = remote_id {
            let content_id = header(part, "Content-ID").map(strip_angle_brackets);
            out.attachments.push(RemoteAttachment {
                remote_id,
                filename: if !filename.is_empty() {
                    filename.to_string()
                } else if content_id.is_some() {
                    "inline".into()
                } else {
                    fallback_name(&mime)
                },
                mime_type: if mime.is_empty() { "application/octet-stream".into() } else { mime.clone() },
                size: body["size"].as_i64().unwrap_or(0),
                content_id,
            });
        }
    }

    if let Some(parts) = part["parts"].as_array() {
        for p in parts {
            walk_part(p, out, deferred);
        }
    }
}

/// Finds the part with `part_id` and decodes the bytes Gmail inlined for it.
pub fn inline_part_bytes(v: &Value, part_id: &str) -> Option<Vec<u8>> {
    fn find<'a>(p: &'a Value, id: &str) -> Option<&'a Value> {
        if p["partId"].as_str() == Some(id) {
            return Some(p);
        }
        p["parts"].as_array()?.iter().find_map(|c| find(c, id))
    }
    let part = find(&v["payload"], part_id)?;
    B64.decode(part["body"]["data"].as_str()?).ok()
}

/// Gmail's snippet field is HTML-escaped, and marketing mail pads its
/// preheader with invisible characters so the real body stays hidden in
/// previews; Gmail then truncates that run with an ellipsis. Strip both so
/// the row shows the text and the CSS handles any overflow.
pub fn clean_snippet(s: &str) -> String {
    let decoded = s
        .replace("&amp;", "&")
        .replace("&lt;", "<")
        .replace("&gt;", ">")
        .replace("&quot;", "\"")
        .replace("&#39;", "'")
        .replace("&nbsp;", " ");
    let invisible = |c: char| {
        matches!(
            c,
            '\u{200B}'..='\u{200F}'
                | '\u{034F}'
                | '\u{FEFF}'
                | '\u{00AD}'
                | '\u{2800}'
                | '\u{2060}'..='\u{2064}'
                | '\u{180E}'
                | '\u{3164}'
                | '\u{115F}'
                | '\u{1160}'
        )
    };
    let mut out = String::with_capacity(decoded.len());
    let mut last_space = false;
    for c in decoded.chars() {
        if invisible(c) {
            continue;
        }
        if c.is_whitespace() {
            if !last_space {
                out.push(' ');
            }
            last_space = true;
        } else {
            out.push(c);
            last_space = false;
        }
    }
    // A trailing ellipsis only ever marks Gmail's own truncation.
    out.trim().trim_end_matches('…').trim_end().to_string()
}

#[cfg(test)]
mod body_tests {
    use super::*;
    use serde_json::json;

    fn b64(s: &[u8]) -> String {
        B64.encode(s)
    }

    #[test]
    fn a_message_that_is_only_a_small_attachment_keeps_it() {
        // DMARC reports: the whole message is one zip Gmail sends inline.
        let v = json!({"payload": {
            "partId": "", "mimeType": "application/zip", "filename": "google.com!example.com!1.zip",
            "headers": [{"name": "Content-Disposition", "value": "attachment; filename=\"google.com!example.com!1.zip\""}],
            "body": {"size": 3, "data": b64(b"PK\x03")}
        }});
        let (body, deferred) = parse_body_parts(&v);
        assert!(deferred.is_empty());
        assert_eq!(body.attachments.len(), 1);
        assert_eq!(body.attachments[0].remote_id, "part:");
        assert_eq!(inline_part_bytes(&v, "").unwrap(), b"PK\x03");
    }

    #[test]
    fn html_with_a_content_id_is_still_the_body() {
        let v = json!({"payload": {"mimeType": "multipart/alternative", "parts": [
            {"partId": "0", "mimeType": "text/plain", "filename": "", "headers": [], "body": {"data": b64(b"hi")}},
            {"partId": "1", "mimeType": "text/html", "filename": "",
             "headers": [{"name": "Content-ID", "value": "<body@x>"}, {"name": "Content-Type", "value": "text/html; charset=\"ISO-8859-1\""}],
             "body": {"data": b64(b"<p>caf\xe9</p>")}}
        ]}});
        let (body, _) = parse_body_parts(&v);
        assert_eq!(body.html.as_deref(), Some("<p>caf\u{e9}</p>"));
        assert_eq!(body.text.as_deref(), Some("hi"));
        assert!(body.attachments.is_empty());
    }

    #[test]
    fn large_bodies_are_fetched_by_reference() {
        let v = json!({"payload": {"mimeType": "text/html", "filename": "", "headers": [], "body": {"attachmentId": "ANGj", "size": 900000}}});
        let (body, deferred) = parse_body_parts(&v);
        assert!(body.html.is_none() && body.attachments.is_empty());
        assert_eq!(deferred.len(), 1);
        assert!(deferred[0].html);
    }
}

#[cfg(test)]
mod snippet_tests {
    use super::clean_snippet;

    #[test]
    fn strips_preheader_padding_and_trailing_ellipsis() {
        let raw = "Unlock a free trial of LinkedIn Premium \u{034F} \u{034F} \u{034F} \u{200C} …";
        assert_eq!(clean_snippet(raw), "Unlock a free trial of LinkedIn Premium");
        assert_eq!(clean_snippet("a &amp; b&nbsp;c"), "a & b c");
        assert_eq!(clean_snippet("Ends with a period."), "Ends with a period.");
    }
}
