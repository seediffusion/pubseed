//! AnyAudio client, for the network's JSON API at `/api` (its reference is
//! at <https://anyaud.io/help/api>, for signed-in accounts).
//!
//! Requests are signed in with a bearer token: either a personal API key the
//! user made on the site, or an access token from signing in through the
//! browser. That second way needs Pubseed's registered application, whose id
//! and secret are put in at build time from `PUBSEED_ANYAUDIO_APP_ID` and
//! `PUBSEED_ANYAUDIO_APP_SECRET`, and are never in the repository. Builds
//! without them sign in with a key only.

use crate::api::{
    Audio, AudioPage, Comment, Counting, Listing, LiveEvent, Notification, Profile, Result,
    SIGN_IN_FIRST, Source, StreamPage, Tag, User, net, write_download,
};
use base64::Engine;
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use reqwest::blocking::multipart::{Form, Part};
use reqwest::blocking::{Client, RequestBuilder, Response};
use reqwest::header::AUTHORIZATION;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use std::io::{Read, Write};
use std::net::{TcpListener, TcpStream};
use std::path::Path;
use std::sync::atomic::{AtomicBool, AtomicU64};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

/// Pubseed's application on AnyAudio, when this build has one.
const APP_ID: Option<&str> = option_env!("PUBSEED_ANYAUDIO_APP_ID");
const APP_SECRET: Option<&str> = option_env!("PUBSEED_ANYAUDIO_APP_SECRET");

/// Label and `sort` value for the home feed. Newest first comes first, as it
/// does for AudioPub, since a feed is checked for new posts only when sorted
/// that way.
pub const SORTS: [(&str, &str); 7] = [
    ("Newest first", "newest"),
    ("Oldest first", "oldest"),
    ("Most viewed", "mostviewed"),
    ("Most liked", "mostliked"),
    ("Popular", "popular"),
    ("Longest", "longest"),
    ("Shortest", "shortest"),
];

/// The largest upload an account starts with. The site says when one of its
/// upgrades allows more.
pub const MAX_UPLOAD_BYTES: u64 = 80 * 1024 * 1024;

const SIGNED_OUT: &str = "Your AnyAudio sign-in has run out. Use File, Sign in to sign in again.";

/// How a user is signed in. Saved, as JSON, in Windows Credential Manager.
#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
#[serde(tag = "kind", rename_all = "lowercase")]
enum SignIn {
    /// A personal API key from the site's Settings, API.
    Key { key: String },
    /// Tokens from signing in through the browser. The access token lasts a
    /// short while; the refresh token gets a new pair, once.
    App {
        access: String,
        refresh: String,
        /// When the access token runs out, in Unix seconds.
        expires: u64,
    },
}

/// Whether this build can sign in through the browser.
pub fn browser_sign_in_available() -> bool {
    APP_ID.is_some_and(|id| !id.is_empty()) && APP_SECRET.is_some_and(|s| !s.is_empty())
}

/// A browser sign-in waiting for the browser to come back.
pub struct PendingSignIn {
    listener: TcpListener,
    redirect_uri: String,
    state: String,
    verifier: String,
    /// The page to open in the browser.
    pub url: String,
}

pub struct AnyAudio {
    http: Client,
    /// No overall timeout: uploads, downloads and playback take their time.
    streaming: Client,
    pub base: String,
    sign_in: Mutex<Option<SignIn>>,
    /// Held while tokens are renewed. A refresh token works once, so two
    /// requests renewing at the same time would sign the user out.
    renewing: Mutex<()>,
    /// The signed-in user, looked up once.
    me: Mutex<Option<User>>,
}

fn now() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

fn random_text(bytes: usize) -> String {
    let mut buffer = vec![0u8; bytes];
    getrandom::getrandom(&mut buffer).expect("random numbers");
    URL_SAFE_NO_PAD.encode(buffer)
}

/// The error a response carries: `error`, or the list in `errors`.
fn error_in(body: &Value) -> Option<String> {
    if let Some(error) = body["error"].as_str() {
        return Some(error.to_string());
    }
    let errors: Vec<&str> = body["errors"]
        .as_array()?
        .iter()
        .filter_map(Value::as_str)
        .collect();
    (!errors.is_empty()).then(|| errors.join(". "))
}

/// Who someone is, from a username and the display name if there is one.
fn user(username: &str, displayname: Option<&str>) -> User {
    User {
        id: username.to_string(),
        name: username.to_string(),
        display_name: displayname
            .filter(|name| !name.trim().is_empty())
            .unwrap_or(username)
            .to_string(),
        bio: String::new(),
    }
}

fn clip_to_audio(clip: &Value) -> Audio {
    let username = clip["username"].as_str().unwrap_or_default();
    Audio {
        id: clip["id"].as_str().unwrap_or_default().to_string(),
        title: clip["title"].as_str().unwrap_or_default().to_string(),
        description: clip["description"].as_str().unwrap_or_default().to_string(),
        plays: clip["views"].as_i64().unwrap_or(0),
        favorite_count: clip["likes"].as_i64().unwrap_or(0),
        is_favorited: clip["liked"].as_bool(),
        // Seconds here, milliseconds in the rest of Pubseed.
        created_at: clip["timestamp"].as_i64().unwrap_or(0) * 1000,
        user: (!username.is_empty()).then(|| user(username, clip["displayname"].as_str())),
        path: String::new(),
        extension: clip["format"].as_str().unwrap_or_default().to_string(),
    }
}

fn to_comment(comment: &Value) -> Comment {
    Comment {
        // A number here; Pubseed keeps ids as text.
        id: match &comment["id"] {
            Value::String(id) => id.clone(),
            id => id.to_string(),
        },
        content: comment["comment"].as_str().unwrap_or_default().to_string(),
        created_at: comment["timestamp"].as_i64().unwrap_or(0) * 1000,
        user: user(comment["username"].as_str().unwrap_or_default(), None),
        replies: None,
    }
}

/// A clip listing's clips, leaving out playlists, live streams and anything
/// without an id.
fn clips_in(body: &Value) -> Vec<Audio> {
    body["clips"]
        .as_array()
        .into_iter()
        .flatten()
        .filter(|clip| clip["type"].as_str().is_none_or(|kind| kind == "clip"))
        .filter(|clip| clip["format"] != "stream")
        .map(clip_to_audio)
        .filter(|audio| !audio.id.is_empty())
        .collect()
}

impl AnyAudio {
    /// `saved` is the sign-in as `token` gave it, kept from last time.
    pub fn new(site_url: &str, saved: Option<String>) -> Self {
        let agent = concat!("pubseed/", env!("CARGO_PKG_VERSION"));
        let builder = || {
            Client::builder()
                .user_agent(agent)
                .connect_timeout(Duration::from_secs(10))
        };
        Self {
            http: builder()
                .timeout(Duration::from_secs(30))
                .build()
                .expect("HTTP client"),
            streaming: builder().timeout(None).build().expect("HTTP client"),
            base: site_url.trim_end_matches('/').to_string(),
            sign_in: Mutex::new(saved.and_then(|text| serde_json::from_str(&text).ok())),
            renewing: Mutex::new(()),
            me: Mutex::new(None),
        }
    }

    /// The sign-in to save, as text, if someone is signed in.
    pub fn token(&self) -> Option<String> {
        let sign_in = self.sign_in.lock().unwrap();
        sign_in
            .as_ref()
            .and_then(|sign_in| serde_json::to_string(sign_in).ok())
    }

    fn signed_in(&self) -> bool {
        self.sign_in.lock().unwrap().is_some()
    }

    /// Forgets the sign-in here and in Credential Manager.
    fn forget(&self) {
        *self.sign_in.lock().unwrap() = None;
        *self.me.lock().unwrap() = None;
        crate::config::store_sign_in(&self.base, None);
    }

    /// Signs out, telling the site the token is done with when it came from
    /// signing in through the browser. A personal key is left working: the
    /// user made it and can remove it on the site.
    pub fn sign_out(&self) {
        let sign_in = self.sign_in.lock().unwrap().take();
        *self.me.lock().unwrap() = None;
        if let Some(SignIn::App { access, .. }) = sign_in {
            let _ = self
                .http
                .post(format!("{}/api/auth/logout", self.base))
                .bearer_auth(access)
                .send();
        }
    }

    fn remember(&self, sign_in: SignIn) {
        if let Ok(text) = serde_json::to_string(&sign_in) {
            crate::config::store_sign_in(&self.base, Some(&text));
        }
        *self.sign_in.lock().unwrap() = Some(sign_in);
    }

    /// The bearer token to send, renewing it first if it's about to run out.
    fn bearer(&self) -> Result<Option<String>> {
        let sign_in = self.sign_in.lock().unwrap().clone();
        match sign_in {
            None => Ok(None),
            Some(SignIn::Key { key }) => Ok(Some(key)),
            Some(SignIn::App {
                access,
                refresh,
                expires,
            }) => {
                if now() + 60 < expires {
                    Ok(Some(access))
                } else {
                    self.renew(&refresh).map(Some)
                }
            }
        }
    }

    /// Swaps the refresh token for a new pair and returns the new access
    /// token. If another request renewed it first, that one's is used.
    fn renew(&self, refresh: &str) -> Result<String> {
        let _renewing = self.renewing.lock().unwrap();
        if let Some(SignIn::App {
            access,
            refresh: current,
            ..
        }) = self.sign_in.lock().unwrap().clone()
            && current != refresh
        {
            return Ok(access);
        }
        let (Some(id), Some(secret)) = (APP_ID, APP_SECRET) else {
            self.forget();
            return Err(SIGNED_OUT.into());
        };
        let response = self
            .http
            .post(format!("{}/api/auth/token", self.base))
            .json(&json!({
                "grant_type": "refresh_token",
                "application_id": id,
                "app_secret": secret,
                "refresh_token": refresh,
            }))
            .send()
            .map_err(net)?;
        if !response.status().is_success() {
            self.forget();
            return Err(SIGNED_OUT.into());
        }
        let tokens: Value = response.json().map_err(net)?;
        let sign_in = Self::tokens(&tokens).ok_or(SIGNED_OUT)?;
        let SignIn::App { access, .. } = &sign_in else {
            unreachable!()
        };
        let access = access.clone();
        self.remember(sign_in);
        Ok(access)
    }

    /// The sign-in a token response gives.
    fn tokens(body: &Value) -> Option<SignIn> {
        Some(SignIn::App {
            access: body["access_token"].as_str()?.to_string(),
            refresh: body["refresh_token"].as_str()?.to_string(),
            expires: now() + body["expires_in"].as_u64().unwrap_or(3600),
        })
    }

    /// Sends a request with the sign-in, if there is one, and reads its JSON.
    /// An access token the site no longer takes is renewed and the request
    /// tried again, once.
    fn send(&self, client: &Client, build: impl Fn(&Client) -> RequestBuilder) -> Result<Value> {
        let response = self.send_raw(client, &build)?;
        let status = response.status();
        let body: Value = response
            .json()
            .map_err(|_| format!("The server answered {status}"))?;
        if status.is_success() && body["success"] != false {
            return Ok(body);
        }
        Err(match (status.as_u16(), error_in(&body)) {
            (_, Some(error)) => error,
            (401, None) => SIGN_IN_FIRST.to_string(),
            (403, None) => "AnyAudio doesn't let you do that".to_string(),
            (404, None) => "That wasn't found on AnyAudio".to_string(),
            (429, None) => "AnyAudio says to slow down. Try again in a minute.".to_string(),
            _ => format!("The server answered {status}"),
        })
    }

    /// As `send`, but gives back the response as it came.
    fn send_raw(
        &self,
        client: &Client,
        build: &impl Fn(&Client) -> RequestBuilder,
    ) -> Result<Response> {
        let bearer = self.bearer()?;
        let with = |bearer: &Option<String>| {
            let request = build(client);
            match bearer {
                Some(token) => request.header(AUTHORIZATION, format!("Bearer {token}")),
                None => request,
            }
        };
        let response = with(&bearer).send().map_err(net)?;
        if response.status() != reqwest::StatusCode::UNAUTHORIZED {
            return Ok(response);
        }
        let refresh = match self.sign_in.lock().unwrap().clone() {
            Some(SignIn::App { refresh, .. }) => refresh,
            _ => return Ok(response),
        };
        let access = self.renew(&refresh)?;
        with(&Some(access)).send().map_err(net)
    }

    fn get(&self, path: &str, query: &[(&str, String)]) -> Result<Value> {
        let url = format!("{}{path}", self.base);
        self.send(&self.http, |client| client.get(&url).query(query))
    }

    /// Posts JSON to an endpoint that needs someone signed in.
    fn post(&self, path: &str, body: Value) -> Result<Value> {
        if !self.signed_in() {
            return Err(SIGN_IN_FIRST.into());
        }
        let url = format!("{}{path}", self.base);
        self.send(&self.http, |client| client.post(&url).json(&body))
    }

    /// The signed-in user, from the site the first time.
    fn me(&self) -> Option<User> {
        if !self.signed_in() {
            return None;
        }
        self.look_up_me().ok()
    }

    /// Asks the site who is signed in, the first time, saying why if it
    /// can't tell.
    fn look_up_me(&self) -> Result<User> {
        if let Some(me) = self.me.lock().unwrap().clone() {
            return Ok(me);
        }
        let body = self.get("/api/user", &[])?;
        let found = body.get("user").unwrap_or(&body);
        let username = found["username"]
            .as_str()
            .ok_or("AnyAudio didn't give a username")?;
        let me = user(username, found["displayname"].as_str());
        *self.me.lock().unwrap() = Some(me.clone());
        Ok(me)
    }

    /// Signs in with a personal API key, returning who it belongs to.
    pub fn sign_in_with_key(&self, key: &str) -> Result<User> {
        *self.sign_in.lock().unwrap() = Some(SignIn::Key {
            key: key.to_string(),
        });
        *self.me.lock().unwrap() = None;
        match self.me() {
            Some(me) => {
                self.remember(SignIn::Key {
                    key: key.to_string(),
                });
                Ok(me)
            }
            None => {
                *self.sign_in.lock().unwrap() = None;
                Err("AnyAudio didn't accept that key. Check it was copied whole.".into())
            }
        }
    }

    /// Gets a browser sign-in ready: listens on a port of this computer for
    /// the browser to come back to, and works out the page to send it to.
    pub fn start_browser_sign_in(&self) -> Result<PendingSignIn> {
        let id = APP_ID.ok_or("This copy of Pubseed can only sign in with an API key")?;
        let listener = TcpListener::bind("127.0.0.1:0")
            .map_err(|e| format!("Couldn't get ready to sign in: {e}"))?;
        let port = listener
            .local_addr()
            .map_err(|e| format!("Couldn't get ready to sign in: {e}"))?
            .port();
        let redirect_uri = format!("http://127.0.0.1:{port}/callback");
        let state = random_text(16);
        let verifier = random_text(32);
        let challenge = URL_SAFE_NO_PAD.encode(Sha256::digest(verifier.as_bytes()));
        let mut url = reqwest::Url::parse(&format!("{}/oauth/authorize", self.base))
            .map_err(|e| e.to_string())?;
        url.query_pairs_mut()
            .append_pair("client_id", id)
            .append_pair("redirect_uri", &redirect_uri)
            .append_pair("state", &state)
            .append_pair("code_challenge", &challenge)
            .append_pair("code_challenge_method", "S256");
        Ok(PendingSignIn {
            listener,
            redirect_uri,
            state,
            verifier,
            url: url.into(),
        })
    }

    /// Waits for the browser to come back from AnyAudio, for up to five
    /// minutes, then finishes signing in. Blocks.
    pub fn finish_browser_sign_in(&self, pending: PendingSignIn) -> Result<User> {
        let (Some(id), Some(secret)) = (APP_ID, APP_SECRET) else {
            return Err("This copy of Pubseed can only sign in with an API key".into());
        };
        let code = wait_for_code(&pending)?;
        let response = self
            .http
            .post(format!("{}/api/auth/token", self.base))
            .json(&json!({
                "grant_type": "authorization_code",
                "application_id": id,
                "app_secret": secret,
                "code": code,
                "redirect_uri": pending.redirect_uri,
                "code_verifier": pending.verifier,
            }))
            .send()
            .map_err(net)?;
        let status = response.status();
        let body: Value = response.json().unwrap_or_default();
        let sign_in = Self::tokens(&body).ok_or_else(|| {
            error_in(&body).unwrap_or_else(|| format!("AnyAudio answered {status}"))
        })?;
        *self.sign_in.lock().unwrap() = Some(sign_in.clone());
        *self.me.lock().unwrap() = None;
        match self.look_up_me() {
            Ok(me) => {
                self.remember(sign_in);
                Ok(me)
            }
            Err(error) => {
                *self.sign_in.lock().unwrap() = None;
                let granted = body["scope"].as_str().unwrap_or("nothing said");
                Err(format!(
                    "Signed in, but AnyAudio didn't say who you are. It said: {error}. \
                     Access given: {granted}"
                ))
            }
        }
    }

    pub fn listing(&self, source: &Source, sort: usize, page: u32) -> Result<Listing> {
        let mut query = vec![
            ("page", page.to_string()),
            ("details", "1".to_string()),
            ("content_type", "clip".to_string()),
        ];
        match source {
            Source::Home => {
                let (_, value) = SORTS[sort.min(SORTS.len() - 1)];
                query.push(("sort", value.to_string()));
            }
            Source::Subscriptions => {
                return Err("AnyAudio doesn't have subscriptions".into());
            }
            Source::Favorites => {
                return Err("AnyAudio doesn't keep a list of the audio you like".into());
            }
            Source::Search(text) => {
                query.push(("q", text.clone()));
                query.push(("sort", "newest".to_string()));
            }
            Source::User(username) => {
                query.push(("username", username.clone()));
                query.push(("sort", "newest".to_string()));
                // Someone's uploads, whatever tags this account browses by.
                query.push(("tags", String::new()));
            }
        }
        let body = self.get("/api/audio", &query)?;
        let audios = clips_in(&body);
        let total = body["total"].as_u64().unwrap_or(0);
        // A full page is as long as this one, unless this is the last.
        let shown = u64::from(page.saturating_sub(1)) * audios.len() as u64 + audios.len() as u64;
        let has_more = !audios.is_empty() && shown < total;
        let profile = match source {
            Source::User(username) if self.signed_in() => Some(self.profile(username)?),
            // Only signed-in accounts can look people up, so this is all
            // that's known of them, from what they posted.
            Source::User(username) => Some(Profile {
                user: audios
                    .first()
                    .and_then(|audio| audio.user.clone())
                    .unwrap_or_else(|| user(username, None)),
                subscribers: -1,
                is_subscribed: false,
                stream: None,
            }),
            _ => None,
        };
        Ok(Listing {
            streams: Vec::new(),
            audios,
            has_more,
            user: self.me(),
            profile,
        })
    }

    /// Someone's profile. AnyAudio has no subscribers; people like each
    /// other instead, so that count is the number of likes.
    fn profile(&self, username: &str) -> Result<Profile> {
        let body = self
            .get("/api/user", &[("username", username.to_string())])
            .map_err(|error| match error.as_str() {
                "That wasn't found on AnyAudio" => "That user was not found".to_string(),
                _ => error,
            })?;
        let found = &body["user"];
        Ok(Profile {
            user: user(
                found["username"].as_str().unwrap_or(username),
                found["displayname"].as_str(),
            ),
            subscribers: found["likes"].as_i64().unwrap_or(0),
            is_subscribed: false,
            stream: None,
        })
    }

    pub fn audio(&self, id: &str) -> Result<AudioPage> {
        let body = self.get("/api/audio", &[("id", id.to_string())])?;
        let clip = body.get("clip").unwrap_or(&body);
        let audio = clip_to_audio(clip);
        if audio.id.is_empty() {
            return Err("That audio wasn't found".into());
        }
        if clip["format"] == "stream" {
            return Err("This is a live stream, not a recording".into());
        }
        let comments = clip["comments"]
            .as_array()
            .into_iter()
            .flatten()
            .map(to_comment)
            .collect();
        Ok(AudioPage {
            audio,
            comments,
            is_subscribed: false,
            is_following: false,
            can_edit: clip["is_owner"].as_bool().unwrap_or(false),
            remaining_edits: None,
        })
    }

    pub fn stream(&self, _id: &str) -> Result<StreamPage> {
        Err("Pubseed can't join AnyAudio's live streams yet".into())
    }

    pub fn notifications(&self) -> Result<Vec<Notification>> {
        Err("AnyAudio doesn't have notifications".into())
    }

    pub fn unread_notifications(&self) -> Result<i64> {
        Ok(0)
    }

    /// Likes an audio. A like can't be taken back on AnyAudio.
    pub fn set_favorite(&self, audio_id: &str, favorite: bool) -> Result<()> {
        if !favorite {
            return Err("AnyAudio doesn't let you take a like back".into());
        }
        self.post("/api/audio/like", json!({ "audio_id": audio_id }))
            .map(|_| ())
    }

    pub fn set_following(&self, _audio_id: &str, _follow: bool) -> Result<()> {
        Err("AnyAudio doesn't tell you about new comments".into())
    }

    pub fn set_subscribed(&self, _path: &str, _subscribe: bool) -> Result<()> {
        Err("AnyAudio doesn't have subscriptions".into())
    }

    /// Posts a comment. AnyAudio's comments have no replies, so `parent` is
    /// never given.
    pub fn add_comment(&self, audio_id: &str, text: &str, _parent: Option<&str>) -> Result<()> {
        self.post(
            "/api/comment",
            json!({ "audio_id": audio_id, "comment": text }),
        )
        .map(|_| ())
    }

    pub fn delete_comment(&self, _audio_id: &str, comment_id: &str) -> Result<()> {
        let id: i64 = comment_id
            .parse()
            .map_err(|_| "That comment can't be deleted".to_string())?;
        self.post("/api/comment/delete", json!({ "comment_id": id }))
            .map(|_| ())
    }

    pub fn delete_notification(&self, _id: &str) -> Result<()> {
        Err("AnyAudio doesn't have notifications".into())
    }

    pub fn clear_notifications(&self) -> Result<()> {
        Err("AnyAudio doesn't have notifications".into())
    }

    /// The tags an upload can be filed under, leaving out the ones only the
    /// site applies, and the paid "promoted" one.
    pub fn tags(&self) -> Result<Vec<Tag>> {
        let body = self.get(
            "/api/tags",
            &[
                ("exclude_system", "1".to_string()),
                ("audio", "bulk".to_string()),
            ],
        )?;
        Ok(body["tags"]
            .as_array()
            .into_iter()
            .flatten()
            .filter(|tag| tag["system_only"] != true)
            // Paid for, and refused unless the payment is confirmed. The
            // site lists it anyway, ticked by default.
            .filter(|tag| tag["name"] != "promoted")
            .filter_map(|tag| {
                Some(Tag {
                    id: tag["id"].as_i64()?,
                    name: tag["name"].as_str()?.to_string(),
                    preselected: tag["autoselect"].as_bool().unwrap_or(false),
                })
            })
            .collect())
    }

    /// Uploads an MP3 or FLAC file and returns its id. `sent` counts the
    /// bytes of the file sent so far.
    pub fn upload(
        &self,
        file: &Path,
        title: &str,
        description: &str,
        tags: &[i64],
        sent: Arc<AtomicU64>,
    ) -> Result<String> {
        if !self.signed_in() {
            return Err(SIGN_IN_FIRST.into());
        }
        let name = file
            .file_name()
            .and_then(|name| name.to_str())
            .unwrap_or("audio")
            .to_string();
        let length = std::fs::metadata(file)
            .map_err(|e| format!("Couldn't read the audio: {e}"))?
            .len();
        // Asked first, so a file that's too big or an upload limit that's
        // been reached is said before it's all sent.
        self.post(
            "/api/upload/preflight",
            json!({ "file_name": name, "file_size": length }),
        )?;
        let file = file.to_path_buf();
        let url = format!("{}/api/upload", self.base);
        let body = self.send(&self.streaming, |client| {
            let reader = match std::fs::File::open(&file) {
                Ok(reader) => reader,
                // Sent empty, for the site to refuse; it was readable a
                // moment ago, so this is unlikely.
                Err(_) => return client.post(&url),
            };
            let part = Part::reader_with_length(
                Counting {
                    inner: reader,
                    sent: sent.clone(),
                },
                length,
            )
            .file_name(name.clone());
            let mut form = Form::new()
                .text("title", title.to_string())
                .text("description", description.to_string())
                .text("comments", "true")
                .text("privacy", "public")
                .part("audiofile", part);
            for tag in tags {
                form = form.text("tags", tag.to_string());
            }
            sent.store(0, std::sync::atomic::Ordering::Relaxed);
            // Plain JSON at the end, rather than progress lines for a FLAC.
            client
                .post(&url)
                .query(&[("progress", "0")])
                .multipart(form)
        })?;
        match body["audio_id"].as_str() {
            Some(id) if !id.is_empty() => Ok(id.to_string()),
            _ => Err("The upload went through, but the site didn't say where it is".into()),
        }
    }

    pub fn edit_audio(&self, audio_id: &str, title: &str, description: &str) -> Result<()> {
        self.post(
            "/api/audio/update",
            json!({ "audio_id": audio_id, "title": title, "description": description }),
        )
        .map(|_| ())
    }

    pub fn delete_audio(&self, audio_id: &str) -> Result<()> {
        self.post("/api/audio/delete", json!({ "audio_id": audio_id }))
            .map(|_| ())
    }

    /// Counts a play, once playback has started, as the site asks.
    pub fn register_play(&self, audio_id: &str) {
        let url = format!("{}/api/audio/view", self.base);
        let body = json!({ "audio_id": audio_id });
        let _ = self.send(&self.http, |client| client.post(&url).json(&body));
    }

    pub fn send_chat(&self, _stream_id: &str, _content: &str) -> Result<()> {
        Err("Pubseed can't join AnyAudio's live streams yet".into())
    }

    /// Downloads an audio's file to `to`.
    pub fn save_audio(&self, audio: &Audio, to: &Path) -> Result<()> {
        let url = format!("{}/audiodownload", self.base);
        let response = self.send_raw(&self.streaming, &|client: &Client| {
            client.get(&url).query(&[("audio", audio.id.as_str())])
        });
        write_download(response, to)
    }

    /// Opens an audio for playback, signed in so audio only for signed-in
    /// listeners plays too.
    pub fn open_audio(&self, url: &str) -> Result<Response> {
        let response = self.send_raw(&self.streaming, &|client: &Client| client.get(url))?;
        if !response.status().is_success() {
            return Err(match response.status().as_u16() {
                401 => "Sign in to play this. Use File, Sign in.".to_string(),
                403 => "This audio isn't open to you".to_string(),
                status => format!("The server answered {status}"),
            });
        }
        Ok(response)
    }

    pub fn follow_events(
        &self,
        _stream_id: &str,
        _cancel: &AtomicBool,
        _on_event: impl FnMut(LiveEvent),
    ) {
    }
}

/// Waits for the browser to arrive at the callback, answers it with a page
/// saying what happened, and returns the code it brought.
fn wait_for_code(pending: &PendingSignIn) -> Result<String> {
    let deadline = Instant::now() + Duration::from_secs(300);
    pending
        .listener
        .set_nonblocking(true)
        .map_err(|e| e.to_string())?;
    loop {
        if Instant::now() > deadline {
            return Err("Signing in took too long. Try again.".into());
        }
        let mut stream = match pending.listener.accept() {
            Ok((stream, _)) => stream,
            Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => {
                std::thread::sleep(Duration::from_millis(200));
                continue;
            }
            Err(error) => return Err(format!("Couldn't finish signing in: {error}")),
        };
        let Some(target) = request_target(&mut stream) else {
            continue;
        };
        let Ok(url) = reqwest::Url::parse(&format!("http://127.0.0.1{target}")) else {
            continue;
        };
        if url.path() != "/callback" {
            respond(&mut stream, "404 Not Found", "Not found.");
            continue;
        }
        let value = |name: &str| {
            url.query_pairs()
                .find(|(key, _)| key == name)
                .map(|(_, value)| value.into_owned())
        };
        if value("state").as_deref() != Some(pending.state.as_str()) {
            respond(
                &mut stream,
                "400 Bad Request",
                "This sign-in wasn't started by Pubseed.",
            );
            continue;
        }
        if let Some(error) = value("error") {
            respond(
                &mut stream,
                "200 OK",
                "Pubseed wasn't signed in. You can close this tab.",
            );
            return Err(match error.as_str() {
                "access_denied" => "Signing in was cancelled".to_string(),
                _ => format!("AnyAudio said: {error}"),
            });
        }
        let Some(code) = value("code") else {
            respond(
                &mut stream,
                "400 Bad Request",
                "Nothing came back from AnyAudio.",
            );
            return Err("Nothing came back from AnyAudio".into());
        };
        respond(
            &mut stream,
            "200 OK",
            "Pubseed is signed in to AnyAudio. You can close this tab and go back to Pubseed.",
        );
        return Ok(code);
    }
}

/// The path and query of an HTTP request, from its first line.
fn request_target(stream: &mut TcpStream) -> Option<String> {
    stream.set_nonblocking(false).ok()?;
    stream.set_read_timeout(Some(Duration::from_secs(5))).ok()?;
    let mut buffer = [0u8; 8192];
    let mut read = 0;
    while read < buffer.len() {
        let count = stream.read(&mut buffer[read..]).ok()?;
        if count == 0 {
            break;
        }
        read += count;
        if buffer[..read].windows(2).any(|pair| pair == b"\r\n") {
            break;
        }
    }
    let text = String::from_utf8_lossy(&buffer[..read]);
    let mut words = text.lines().next()?.split_whitespace();
    (words.next()? == "GET").then_some(())?;
    words.next().map(str::to_string)
}

fn respond(stream: &mut TcpStream, status: &str, message: &str) {
    let page = format!(
        "<!DOCTYPE html><html lang=\"en\"><head><meta charset=\"utf-8\">\
         <title>Pubseed</title></head><body><h1>Pubseed</h1><p>{message}</p></body></html>"
    );
    let _ = write!(
        stream,
        "HTTP/1.1 {status}\r\nContent-Type: text/html; charset=utf-8\r\n\
         Content-Length: {}\r\nConnection: close\r\n\r\n{page}",
        page.len()
    );
    let _ = stream.flush();
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_listing_becomes_audios() {
        let body = json!({
            "clips": [
                {
                    "id": "abc", "title": "Hello", "description": "Hi", "views": 7,
                    "likes": 2, "liked": true, "timestamp": 1_700_000_000,
                    "username": "sam", "displayname": "Sam", "format": "mp3",
                    "type": "clip"
                },
                { "id": "p1", "title": "A playlist", "type": "playlist" },
                { "id": "s1", "title": "A stream", "type": "clip", "format": "stream" },
                { "id": "def", "title": "No name", "username": "lee", "displayname": "" }
            ],
            "total": 3
        });
        let audios = clips_in(&body);
        assert_eq!(audios.len(), 2);
        let first = &audios[0];
        assert_eq!(first.id, "abc");
        assert_eq!(first.plays, 7);
        assert_eq!(first.favorite_count, 2);
        assert_eq!(first.is_favorited, Some(true));
        assert_eq!(first.created_at, 1_700_000_000_000);
        assert_eq!(first.extension, "mp3");
        let uploader = first.user.as_ref().unwrap();
        assert_eq!(
            (uploader.id.as_str(), uploader.display_name.as_str()),
            ("sam", "Sam")
        );
        // With no display name, the username stands in.
        assert_eq!(audios[1].user.as_ref().unwrap().display_name, "lee");
    }

    #[test]
    fn comments_keep_their_numbers_as_text() {
        let comment = to_comment(&json!({
            "id": 42, "username": "sam", "comment": "Nice", "timestamp": 5
        }));
        assert_eq!(comment.id, "42");
        assert_eq!(comment.content, "Nice");
        assert_eq!(comment.created_at, 5000);
        assert_eq!(comment.user.id, "sam");
    }

    #[test]
    fn errors_are_read_from_either_field() {
        assert_eq!(
            error_in(&json!({ "error": "File is too large." })).as_deref(),
            Some("File is too large.")
        );
        assert_eq!(
            error_in(&json!({ "errors": ["Title required", "Pick a tag"] })).as_deref(),
            Some("Title required. Pick a tag")
        );
        assert_eq!(error_in(&json!({ "success": true })), None);
    }

    #[test]
    fn a_sign_in_saves_and_loads_back() {
        let sign_in = SignIn::App {
            access: "a".into(),
            refresh: "r".into(),
            expires: 10,
        };
        let text = serde_json::to_string(&sign_in).unwrap();
        let client = AnyAudio::new("https://anyaudio-test.invalid", Some(text.clone()));
        assert_eq!(client.token().as_deref(), Some(text.as_str()));
        let key = AnyAudio::new(
            "https://anyaudio-test.invalid",
            Some(r#"{"kind":"key","key":"k"}"#.into()),
        );
        assert_eq!(key.bearer().unwrap().as_deref(), Some("k"));
        assert_eq!(
            AnyAudio::new("https://x.invalid", Some("junk".into())).token(),
            None
        );
    }

    /// Reads the real site's public listings, signed out.
    /// Run with `cargo test live_site -- --ignored`.
    #[test]
    #[ignore]
    fn live_site_listings_parse() {
        let api = AnyAudio::new("https://anyaud.io", None);
        let listing = api.listing(&Source::Home, 0, 1).unwrap();
        assert!(!listing.audios.is_empty() && listing.has_more);
        assert!(listing.user.is_none());
        let first = &listing.audios[0];
        assert!(!first.id.is_empty() && !first.title.is_empty() && first.created_at > 0);
        let next = api.listing(&Source::Home, 0, 2).unwrap();
        assert!(next.audios.iter().all(|audio| audio.id != first.id));
        let page = api.audio(&first.id).unwrap();
        assert_eq!(page.audio.id, first.id);
        assert!(!page.can_edit);
        let uploader = first.user.clone().unwrap();
        let theirs = api
            .listing(&Source::User(uploader.id.clone()), 0, 1)
            .unwrap();
        assert_eq!(theirs.profile.unwrap().user.id, uploader.id);
        assert!(
            theirs
                .audios
                .iter()
                .all(|audio| audio.user.as_ref().unwrap().id == uploader.id)
        );
        let found = api
            .listing(&Source::Search(first.title.clone()), 0, 1)
            .unwrap();
        assert!(found.audios.iter().any(|audio| audio.id == first.id));
        assert!(!api.tags().unwrap().is_empty());
        let url = format!("https://anyaud.io/audiodata?id={}", first.id);
        assert!(api.open_audio(&url).is_ok());
        assert_eq!(
            api.set_favorite(&first.id, true).unwrap_err(),
            SIGN_IN_FIRST
        );
    }

    /// Uploads a test clip to the signed-in account, edits it, comments on
    /// it, downloads it and deletes it all again. Needs a saved AnyAudio
    /// sign-in, and posts publicly for a minute, so it's only run on purpose:
    /// `cargo test live_site_signed_in -- --ignored --nocapture`.
    #[test]
    #[ignore]
    fn live_site_signed_in_round_trip() {
        let cfg = crate::config::Config {
            network: crate::config::Network::AnyAudio,
            ..crate::config::Config::default()
        };
        let api = AnyAudio::new(&cfg.anyaudio_url, cfg.token());
        let me = api.look_up_me().expect("signed in");
        eprintln!("Signed in as {}", me.display_name);
        let tags = api.tags().unwrap();
        assert!(tags.iter().all(|tag| tag.name != "promoted"));
        let test_tag = tags
            .iter()
            .find(|tag| tag.name == "test")
            .expect("a test tag")
            .id;

        // Five seconds of a quiet tone with a little noise, so the FLAC is
        // over the site's 50 KB smallest upload, made as Pubseed does.
        let folder = tempfile::tempdir().unwrap();
        let (wav, flac) = (
            folder.path().join("tone.wav"),
            folder.path().join("tone.flac"),
        );
        let rate = 22_050u32;
        let mut noise = 12_345u32;
        let samples: Vec<i16> = (0..rate * 5)
            .map(|i| {
                noise = noise.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
                let hiss = (noise >> 16) as i32 % 600 - 300;
                ((i as f32 * 440.0 * std::f32::consts::TAU / rate as f32).sin() * 3000.0) as i16
                    + hiss as i16
            })
            .collect();
        let mut bytes = Vec::new();
        let data_len = samples.len() as u32 * 2;
        for part in [
            &b"RIFF"[..],
            &(36 + data_len).to_le_bytes(),
            b"WAVEfmt ",
            &16u32.to_le_bytes(),
            &1u16.to_le_bytes(),
            &1u16.to_le_bytes(),
            &rate.to_le_bytes(),
            &(rate * 2).to_le_bytes(),
            &2u16.to_le_bytes(),
            &16u16.to_le_bytes(),
            b"data",
            &data_len.to_le_bytes(),
        ] {
            bytes.extend_from_slice(part);
        }
        samples.iter().for_each(|s| bytes.extend(s.to_le_bytes()));
        std::fs::write(&wav, bytes).unwrap();
        crate::flac::convert(&wav, &flac).unwrap();
        eprintln!(
            "The FLAC is {} KB",
            std::fs::metadata(&flac).unwrap().len() / 1024
        );

        let title = "Pubseed test, please ignore";
        let sent = Arc::new(AtomicU64::new(0));
        // Pubseed lets a description be left empty, so that's tried first.
        let id = match api.upload(&flac, title, "", &[test_tag], sent.clone()) {
            Ok(id) => {
                eprintln!("An empty description is accepted");
                id
            }
            Err(error) => {
                eprintln!("An empty description was refused: {error}");
                let description = "Uploaded by Pubseed while testing its AnyAudio support. It's deleted again straight away.";
                api.upload(&flac, title, description, &[test_tag], sent.clone())
                    .unwrap()
            }
        };
        eprintln!(
            "Uploaded {id}, {} bytes sent",
            sent.load(std::sync::atomic::Ordering::Relaxed)
        );

        // Whatever fails from here, the clip is deleted at the end.
        let checks = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            let page = api.audio(&id).unwrap();
            assert_eq!(page.audio.title, title);
            assert!(page.can_edit);
            assert_eq!(page.audio.user.as_ref().unwrap().id, me.id);

            api.edit_audio(
                &id,
                "Pubseed test, please ignore (edited)",
                "Edited by Pubseed",
            )
            .unwrap();
            assert_eq!(
                api.audio(&id).unwrap().audio.title,
                "Pubseed test, please ignore (edited)"
            );
            eprintln!("Edited");

            api.add_comment(&id, "A test comment from Pubseed", None)
                .unwrap();
            let comments = api.audio(&id).unwrap().comments;
            let comment = comments
                .iter()
                .find(|c| c.content == "A test comment from Pubseed")
                .unwrap();
            assert_eq!(comment.user.id, me.id);
            api.delete_comment(&id, &comment.id).unwrap();
            assert!(
                api.audio(&id)
                    .unwrap()
                    .comments
                    .iter()
                    .all(|c| c.id != comment.id)
            );
            eprintln!("Commented and deleted the comment");

            assert!(
                api.set_favorite(&id, true).is_err(),
                "liking your own clip is refused"
            );
            api.register_play(&id);
            let saved = folder.path().join("saved");
            api.save_audio(&page.audio, &saved).unwrap();
            assert!(std::fs::metadata(&saved).unwrap().len() > 0);
            eprintln!("Downloaded it again");
            let mine = api.listing(&Source::User(me.id.clone()), 0, 1).unwrap();
            assert!(mine.audios.iter().any(|audio| audio.id == id));
            assert!(mine.profile.unwrap().subscribers >= 0);
        }));
        api.delete_audio(&id).unwrap();
        eprintln!("Deleted it");
        assert!(api.audio(&id).is_err());
        if let Err(panic) = checks {
            std::panic::resume_unwind(panic);
        }
    }

    /// The browser coming back to the port Pubseed listens on, with the code.
    #[test]
    fn the_browser_brings_the_code_back() {
        let pending = PendingSignIn {
            listener: TcpListener::bind("127.0.0.1:0").unwrap(),
            redirect_uri: String::new(),
            state: "xyz".into(),
            verifier: String::new(),
            url: String::new(),
        };
        let port = pending.listener.local_addr().unwrap().port();
        let browser = std::thread::spawn(move || {
            let visit = |path: &str| {
                let mut stream = TcpStream::connect(("127.0.0.1", port)).unwrap();
                write!(stream, "GET {path} HTTP/1.1\r\nHost: x\r\n\r\n").unwrap();
                let mut answer = String::new();
                let _ = stream.read_to_string(&mut answer);
                answer
            };
            let favicon = visit("/favicon.ico");
            let wrong = visit("/callback?code=bad&state=other");
            let right = visit("/callback?code=the%20code&state=xyz");
            (favicon, wrong, right)
        });
        assert_eq!(wait_for_code(&pending).unwrap(), "the code");
        let (favicon, wrong, right) = browser.join().unwrap();
        assert!(favicon.starts_with("HTTP/1.1 404"));
        assert!(wrong.starts_with("HTTP/1.1 400"));
        assert!(right.contains("You can close this tab"));
    }
}
