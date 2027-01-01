//! The Notes server's JSON API (`server/src/api.ts`), and signing in to it.
//!
//! The app signs in the way an MCP client does: it registers itself
//! (dynamic client registration), opens `/authorize` in the browser, where
//! Cloudflare Access signs the person in, and receives the code on a
//! redirect (RFC 8252), with PKCE: `http://127.0.0.1:<port>/callback` on the
//! Mac, and the app's own scheme on iOS, which stops an app that's behind
//! the browser from listening. Its tokens are bound to the `<server>/mcp` resource, which covers
//! the API under `/mcp/api/`. The refresh token and client ID stay in the
//! Keychain; the access token only in memory.
//!
//! Every call here blocks, so the app runs them off the UI thread.

use std::io::{Read, Write};
use std::net::TcpListener;
use std::sync::Mutex;
use std::time::{Duration, Instant};

use base64::Engine;
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use rune::credentials::Credentials;
use serde::de::DeserializeOwned;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

/// The Keychain item holding the session: its account is the server URL.
const KEYCHAIN_SERVICE: &str = "education.outlearn.notes.session";
/// The Keychain item holding a sign-in the browser hasn't answered.
const PENDING_SERVICE: &str = "education.outlearn.notes.sign-in";
/// How long the browser sign-in may take.
const SIGN_IN_TIMEOUT: Duration = Duration::from_secs(300);

#[derive(Clone, Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Me {
    pub email: String,
    pub name: String,
}

#[derive(Clone, Debug, Deserialize, Serialize)]
pub struct Space {
    pub id: String,
    pub kind: String,
    pub name: String,
    pub role: String,
}

#[derive(Clone, Debug, Default, Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct PageSummary {
    pub id: String,
    pub path: String,
    pub title: String,
    #[serde(default)]
    pub archived: bool,
    /// When it last changed (ISO 8601, UTC), and who changed it.
    #[serde(default)]
    pub updated_at: String,
    #[serde(default)]
    pub updated_by: Option<String>,
}

/// The to-dos on one Space's pages.
#[derive(Clone, Debug, Deserialize)]
pub struct SpaceTodos {
    pub space: TodoSpace,
    pub pages: Vec<PageTodos>,
}

#[derive(Clone, Debug, Deserialize)]
pub struct TodoSpace {
    pub id: String,
    pub kind: String,
}

#[derive(Clone, Debug, Deserialize)]
pub struct PageTodos {
    pub id: String,
    pub path: String,
    pub title: String,
    pub todos: Vec<Todo>,
}

/// Text with its marks, as a rich page has it (`spec/rich-format.md`).
#[derive(Clone, Debug, Default, PartialEq, Deserialize, Serialize)]
pub struct Text {
    pub text: String,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub marks: Vec<serde_json::Value>,
}

#[derive(Clone, Debug, Default, Deserialize, Serialize)]
pub struct Todo {
    pub id: String,
    pub text: String,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub marks: Vec<serde_json::Value>,
    pub checked: bool,
    /// How deep it is in its list, from 0 to 3.
    #[serde(default)]
    pub level: u8,
    /// The to-do it's under.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub parent: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub notes: Option<Text>,
    /// What else the server says of it, so a page kept on the phone keeps it.
    #[serde(flatten)]
    pub rest: serde_json::Map<String, serde_json::Value>,
}

/// A page whose text has the words searched for.
#[derive(Clone, Debug, Deserialize)]
pub struct SearchHit {
    pub space: String,
    pub id: String,
    pub path: String,
    pub title: String,
    /// Where the words are, with them wrapped in `**`.
    pub snippet: String,
}

/// A to-do to add. `id` is made here, so sending it again adds nothing.
#[derive(Default, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct NewTodo<'a> {
    pub id: &'a str,
    pub text: &'a str,
    #[serde(skip_serializing_if = "<[_]>::is_empty")]
    pub marks: &'a [serde_json::Value],
    #[serde(skip_serializing_if = "Option::is_none")]
    pub notes: Option<&'a Text>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub space: Option<&'a str>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub page: Option<&'a str>,
    /// The to-do on the page to put it under, and its text as last read.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub parent: Option<&'a str>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub parent_expect: Option<&'a str>,
}

/// What to change of a to-do. `None` leaves it as it is.
#[derive(Debug, Default, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct TodoChange<'a> {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub checked: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub text: Option<&'a str>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub marks: Option<&'a [serde_json::Value]>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub level: Option<u8>,
    /// The to-do on the page to put it under, last, and its text as last read.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub parent: Option<&'a str>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub parent_expect: Option<&'a str>,
    /// `Some(None)` removes them.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub notes: Option<Option<&'a Text>>,
    /// The notes as last read. If they've changed since, both are kept.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub expect_notes: Option<&'a str>,
}

/// Where a new to-do went.
#[derive(Deserialize)]
pub struct AddedTodo {
    pub space: String,
    pub page: PageSummary,
}

/// A request to the assistant, and how it went.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Turn {
    /// `running`, `done` or `failed`.
    pub status: String,
    pub answer: Option<String>,
    /// The pages the answer came from.
    pub sources: Vec<PageRef>,
    pub changes: Vec<Change>,
}

/// The same private work on every device. The server orders the newest first.
#[derive(Clone, Debug, Default, Deserialize)]
pub struct Personal {
    pub turns: Vec<Request>,
    pub followups: Vec<FollowUp>,
    #[serde(default)]
    pub cards: Vec<Card>,
    pub memory: String,
    pub revision: u32,
    pub weekly: bool,
    pub brief: Option<String>,
}

#[derive(Clone, Debug, Default, Deserialize)]
pub struct Card {
    pub id: String,
    pub kind: String,
    pub state: String,
    pub text: String,
    pub turn: String,
    pub revision: u32,
    pub source: Option<PageRef>,
    #[serde(default)]
    pub additional: Vec<PageRef>,
    pub weeks: Option<u32>,
    pub result: Option<String>,
    pub due: Option<String>,
}

#[derive(Clone, Debug, Deserialize)]
pub struct Request {
    pub id: String,
    pub text: String,
    pub at: String,
    #[serde(flatten)]
    pub turn: Turn,
}

#[derive(Clone, Debug, Default, Deserialize)]
pub struct FollowUp {
    pub id: String,
    pub page: String,
    pub todo: String,
    pub title: String,
    pub draft: String,
    /// Sydney local time, YYYY-MM-DD HH:mm.
    pub due: String,
    pub state: String,
    pub revision: u32,
    pub source: Option<String>,
    pub turn: Option<String>,
    #[serde(default)]
    pub late: bool,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct PageRef {
    pub id: String,
    pub title: String,
}

/// Something the assistant changed.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Change {
    /// `todo` (added), `tick`, `untick` or `page` (created).
    pub kind: String,
    pub text: String,
    pub page: PageRef,
    /// `made`, `undone`, or `kept` when undoing found it changed since.
    pub state: String,
}

#[derive(Deserialize)]
struct PageList {
    pages: Vec<PageSummary>,
}

#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct Page {
    pub id: String,
    pub path: String,
    pub title: String,
    #[serde(default)]
    pub tags: Vec<String>,
    pub updated_at: String,
    #[serde(default)]
    pub updated_by: Option<String>,
    /// `simple` (Markdown blocks) or `rich` (blocks as JSON).
    #[serde(default = "simple")]
    pub format: String,
    pub blocks: Vec<Block>,
    /// The to-dos in the blocks, in order.
    #[serde(default)]
    pub todos: Vec<Todo>,
}

fn simple() -> String {
    "simple".into()
}

impl Page {
    pub fn is_rich(&self) -> bool {
        self.format == "rich"
    }
}

/// A block: its stable ID and, on a simple page, its Markdown. On a rich
/// page, `text` is the block's own text and `rest` its other fields (`rev`,
/// `type`, `marks`…; `spec/rich-format.md`).
#[derive(Clone, Debug, Deserialize, PartialEq, Serialize)]
pub struct Block {
    pub id: String,
    #[serde(default)]
    pub text: String,
    #[serde(flatten)]
    pub rest: serde_json::Map<String, serde_json::Value>,
}

impl Block {
    /// A rich block's type (`paragraph`, `image`…); empty on a simple page.
    pub fn kind(&self) -> &str {
        self.rest.get("type").and_then(|t| t.as_str()).unwrap_or("")
    }

    pub fn rev(&self) -> u64 {
        self.rest.get("rev").and_then(|r| r.as_u64()).unwrap_or(0)
    }
}

/// A change to one block, as the server takes it. `expect` is the block's
/// text the change was based on: if the block has changed since, the server
/// refuses the edit ([`Error::Conflict`]) rather than overwrite it. An
/// insert's `id`, made here, is its first block's: sending it again adds
/// nothing.
#[derive(Clone, Debug, PartialEq, Serialize)]
#[serde(tag = "op", rename_all = "lowercase")]
pub enum Edit {
    Replace {
        block: String,
        text: String,
        expect: String,
    },
    Insert {
        #[serde(skip_serializing_if = "Option::is_none")]
        id: Option<String>,
        after: Option<String>,
        text: String,
    },
    Delete {
        block: String,
        expect: String,
    },
    /// Rich pages: a block as JSON, based on its revision `rev`.
    #[serde(rename = "replace")]
    ReplaceBlock {
        block: String,
        value: serde_json::Value,
        rev: u64,
    },
    #[serde(rename = "insert")]
    InsertBlocks {
        #[serde(skip_serializing_if = "Option::is_none")]
        id: Option<String>,
        after: Option<String>,
        values: Vec<serde_json::Value>,
    },
    #[serde(rename = "delete")]
    DeleteBlock {
        block: String,
        rev: u64,
    },
    /// Moves a block after another (`None`: to the top). Its `rev` stays.
    Move {
        block: String,
        after: Option<String>,
    },
}

#[derive(Debug, PartialEq)]
pub enum Error {
    /// The session is gone (revoked or expired): sign in again.
    SignedOut,
    /// Someone else changed the block since it was loaded; nothing was saved.
    Conflict(String),
    /// The server won't do it (400, 403 or 404), so sending it again won't help.
    Refused(String),
    Other(String),
}

impl std::fmt::Display for Error {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Error::SignedOut => f.write_str("Your session ended. Sign in again."),
            Error::Conflict(message) | Error::Refused(message) | Error::Other(message) => {
                f.write_str(message)
            }
        }
    }
}

type Result<T> = std::result::Result<T, Error>;

fn other(e: impl std::fmt::Display) -> Error {
    Error::Other(e.to_string())
}

/// A request that got no answer, usually for want of a connection.
fn unreachable(server: &str, e: ureq::Error) -> Error {
    eprintln!("notes: no answer from {server}: {e}");
    Error::Other("Couldn't reach the server. Check your connection.".into())
}

/// What the Keychain keeps.
#[derive(Serialize, Deserialize)]
struct Saved {
    client_id: String,
    refresh_token: String,
}

#[derive(Deserialize)]
struct TokenResponse {
    access_token: String,
    #[serde(default)]
    refresh_token: Option<String>,
    #[serde(default)]
    expires_in: Option<u64>,
}

struct Tokens {
    access: Option<(String, Instant)>,
    refresh: Option<String>,
}

/// A signed-in session with one server.
pub struct Api {
    pub server: String,
    client_id: String,
    tokens: Mutex<Tokens>,
    /// Held while refreshing: each refresh replaces the refresh token, so two
    /// at once could save one the server has already dropped.
    refreshing: Mutex<()>,
    http: ureq::Agent,
}

fn agent() -> ureq::Agent {
    ureq::Agent::config_builder()
        .http_status_as_error(false)
        .timeout_global(Some(Duration::from_secs(30)))
        .build()
        .into()
}

/// Trims a server URL typed by a person to its origin form.
pub fn normalize_server(input: &str) -> std::result::Result<String, String> {
    let trimmed = input.trim().trim_end_matches('/');
    if trimmed.is_empty() {
        return Err(
            "Type your Guillam server's address, such as https://notes.example.com.".into(),
        );
    }
    let url = url::Url::parse(trimmed).map_err(|_| format!("\"{trimmed}\" isn't a URL."))?;
    let local = matches!(url.host_str(), Some("localhost" | "127.0.0.1"));
    if url.scheme() != "https" && !(url.scheme() == "http" && local) {
        return Err("The server must use https (or http on localhost).".into());
    }
    Ok(url.origin().ascii_serialization())
}

impl Api {
    fn new(server: String, client_id: String, tokens: Tokens) -> Api {
        Api {
            server,
            client_id,
            tokens: Mutex::new(tokens),
            refreshing: Mutex::new(()),
            http: agent(),
        }
    }

    /// Signed in to a server that never answers, for scenes and tests.
    pub fn unreachable() -> Api {
        let tokens = Tokens {
            access: Some(("token".into(), Instant::now() + Duration::from_secs(3600))),
            refresh: None,
        };
        Api::new("http://127.0.0.1:1".into(), "client".into(), tokens)
    }

    fn resource(&self) -> String {
        format!("{}/mcp", self.server)
    }

    /// The session saved in the Keychain, if any. Doesn't touch the network.
    pub fn restore() -> Option<Api> {
        let found = match Credentials::system().read(KEYCHAIN_SERVICE) {
            Ok(found) => found?,
            Err(e) => {
                eprintln!("notes: couldn't read the session from the Keychain: {e:?}");
                return None;
            }
        };
        let Ok(saved) = serde_json::from_slice::<Saved>(found.secret()) else {
            eprintln!("notes: the saved session in the Keychain isn't readable; sign in again");
            return None;
        };
        let server = found.account().to_string();
        let tokens = Tokens {
            access: None,
            refresh: Some(saved.refresh_token),
        };
        Some(Api::new(server, saved.client_id, tokens))
    }

    /// Signs in through the browser on the Mac. `opened` gets the sign-in URL
    /// once the browser has been asked to open it, so the app can show it too.
    pub fn sign_in(server: &str, opened: impl FnOnce(&str)) -> Result<Api> {
        let listener = TcpListener::bind("127.0.0.1:0").map_err(other)?;
        let redirect = format!(
            "http://127.0.0.1:{}/callback",
            listener.local_addr().map_err(other)?.port()
        );
        let sign_in = SignIn::begin(server, "Guillam for Mac", &redirect)?;
        std::process::Command::new("open")
            .arg(&sign_in.authorize)
            .spawn()
            .map_err(other)?;
        eprintln!("notes: sign in at {}", sign_in.authorize);
        opened(&sign_in.authorize);
        let code = wait_for_code(&listener, &sign_in)?;
        sign_in.finish(&code)
    }

    /// Forgets the session here and in the Keychain.
    pub fn sign_out() {
        Credentials::system().delete(KEYCHAIN_SERVICE).ok();
    }

    fn keep(&self, response: TokenResponse) {
        let mut tokens = self.tokens.lock().unwrap();
        let ttl = Duration::from_secs(response.expires_in.unwrap_or(3600));
        // Refresh a minute early rather than meet an expired token.
        let expires = Instant::now() + ttl.saturating_sub(Duration::from_secs(60));
        tokens.access = Some((response.access_token, expires));
        if let Some(refresh) = response.refresh_token {
            tokens.refresh = Some(refresh);
        }
        if let Some(refresh) = &tokens.refresh {
            let saved = Saved {
                client_id: self.client_id.clone(),
                refresh_token: refresh.clone(),
            };
            let bytes = serde_json::to_vec(&saved).expect("serializes");
            if let Err(e) = Credentials::system().write(KEYCHAIN_SERVICE, &self.server, &bytes) {
                eprintln!("notes: couldn't save the session to the Keychain: {e:?}");
            }
        }
    }

    /// The access token held, if it's still good and isn't `stale`.
    fn held(&self, stale: Option<&str>) -> Option<String> {
        let tokens = self.tokens.lock().unwrap();
        let (token, expires) = tokens.access.as_ref()?;
        (Instant::now() < *expires && stale != Some(token.as_str())).then(|| token.clone())
    }

    /// Gets a new access token, unless another thread just did. `stale` is
    /// one the server turned down.
    fn refresh(&self, stale: Option<&str>) -> Result<String> {
        let _one = self.refreshing.lock().unwrap();
        if let Some(token) = self.held(stale) {
            return Ok(token);
        }
        let refresh = self
            .tokens
            .lock()
            .unwrap()
            .refresh
            .clone()
            .ok_or(Error::SignedOut)?;
        let mut response = self
            .http
            .post(format!("{}/token", self.server))
            .send_form([
                ("grant_type", "refresh_token"),
                ("refresh_token", refresh.as_str()),
                ("client_id", self.client_id.as_str()),
                ("resource", self.resource().as_str()),
            ])
            .map_err(|e| unreachable(&self.server, e))?;
        let status = response.status().as_u16();
        if status == 400 || status == 401 {
            return Err(Error::SignedOut);
        }
        if status != 200 {
            return Err(Error::Other(format!(
                "Refreshing the session failed: {status}"
            )));
        }
        let tokens: TokenResponse = response.body_mut().read_json().map_err(other)?;
        let access = tokens.access_token.clone();
        self.keep(tokens);
        Ok(access)
    }

    fn access_token(&self) -> Result<String> {
        match self.held(None) {
            Some(token) => Ok(token),
            None => self.refresh(None),
        }
    }

    /// Calls `/mcp/api/<path>`: a GET, or with a body a `method` (POST or
    /// PATCH) sending it as JSON. Refreshes the access token once if the
    /// server turns it down.
    fn call<T: DeserializeOwned>(
        &self,
        path: &str,
        body: Option<(&str, serde_json::Value)>,
    ) -> Result<T> {
        let url = format!("{}/mcp/api/{path}", self.server);
        let mut token = self.access_token()?;
        for attempt in 0..2 {
            let auth = format!("Bearer {token}");
            let sent = match &body {
                None => self.http.get(&url).header("authorization", &auth).call(),
                Some(("PATCH", json)) => self
                    .http
                    .patch(&url)
                    .header("authorization", &auth)
                    .send_json(json),
                Some((_, json)) => self
                    .http
                    .post(&url)
                    .header("authorization", &auth)
                    .send_json(json),
            };
            let mut response = sent.map_err(|e| unreachable(&self.server, e))?;
            let status = response.status().as_u16();
            if status == 401 && attempt == 0 {
                token = self.refresh(Some(&token))?;
                continue;
            }
            if status == 401 {
                return Err(Error::SignedOut);
            }
            if !(200..300).contains(&status) {
                #[derive(Deserialize)]
                struct Failure {
                    error: String,
                }
                let message = response
                    .body_mut()
                    .read_json::<Failure>()
                    .map(|f| f.error)
                    .unwrap_or_else(|_| format!("The server answered {status}."));
                return Err(match status {
                    409 => Error::Conflict(message),
                    400 | 403 | 404 => Error::Refused(message),
                    _ => Error::Other(message),
                });
            }
            return response.body_mut().read_json().map_err(other);
        }
        std::unreachable!("the loop returns")
    }

    fn get<T: DeserializeOwned>(&self, path: &str) -> Result<T> {
        self.call(path, None)
    }

    pub fn me(&self) -> Result<Me> {
        self.get("me")
    }

    pub fn spaces(&self) -> Result<Vec<Space>> {
        self.get("spaces")
    }

    pub fn pages(&self, space: &str) -> Result<Vec<PageSummary>> {
        Ok(self
            .get::<PageList>(&format!("spaces/{space}/pages"))?
            .pages)
    }

    /// The Space's archived pages.
    pub fn archived_pages(&self, space: &str) -> Result<Vec<PageSummary>> {
        let list = self.get::<PageList>(&format!("spaces/{space}/pages?archived=1"))?;
        Ok(list.pages.into_iter().filter(|p| p.archived).collect())
    }

    /// Page IDs and Space IDs are URL-safe, so they go in the path as is.
    pub fn page(&self, space: &str, page: &str) -> Result<Page> {
        self.get(&format!("spaces/{space}/pages/{page}"))
    }

    /// Pages in every Space whose text has the words in `query`, each word
    /// matched as a prefix.
    pub fn search(&self, query: &str) -> Result<Vec<SearchHit>> {
        let q: String = query
            .bytes()
            .map(|b| match b {
                b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'.' | b'_' | b'~' => {
                    (b as char).to_string()
                }
                _ => format!("%{b:02X}"),
            })
            .collect();
        self.get(&format!("search?q={q}"))
    }

    /// Every page's to-dos, done ones too.
    pub fn todos(&self) -> Result<Vec<SpaceTodos>> {
        self.get("todos?done=1")
    }

    /// Adds a to-do to a page, or to the personal Space's To-dos page.
    pub fn add_todo(&self, new: &NewTodo) -> Result<AddedTodo> {
        self.call("todos", Some(("POST", serde_json::json!(new))))
    }

    pub fn personal(&self) -> Result<Personal> {
        self.get("assistant")
    }

    pub fn propose(
        &self,
        id: &str,
        page: &str,
        todo: &str,
        due: &str,
        draft: &str,
    ) -> Result<Personal> {
        let body = serde_json::json!({"action":"propose", "id":id, "page":page, "todo":todo, "due":due, "draft":draft});
        self.call("assistant/review", Some(("POST", body)))
    }

    pub fn decide(
        &self,
        id: &str,
        revision: u32,
        action: &str,
        due: &str,
        draft: &str,
    ) -> Result<Personal> {
        let body = serde_json::json!({"id":id, "revision":revision, "action":action, "due":due, "draft":draft});
        self.call("assistant/review", Some(("POST", body)))
    }

    pub fn memory(&self, revision: u32, text: &str) -> Result<Personal> {
        let body = serde_json::json!({"action":"memory", "revision":revision, "text":text});
        self.call("assistant/review", Some(("POST", body)))
    }

    pub fn card(&self, card: &Card, action: &str) -> Result<Personal> {
        let mut body = serde_json::json!({"action":action, "revision":card.revision, "id":card.id});
        if action == "accept" && card.kind == "review" {
            let pages: Vec<_> = card
                .source
                .iter()
                .chain(&card.additional)
                .map(|p| &p.id)
                .collect();
            body["pages"] = serde_json::json!(pages);
            if let Some(weeks) = card.weeks {
                body["weeks"] = weeks.into();
            }
        }
        self.call("assistant/review", Some(("POST", body)))
    }

    pub fn weekly(&self, enabled: bool) -> Result<Personal> {
        let body = serde_json::json!({"action":"weekly", "enabled":enabled});
        self.call("assistant/review", Some(("POST", body)))
    }

    /// Asks the assistant. `id` is made here: sending the same one again never
    /// runs it twice. One that takes long comes back `running`.
    pub fn ask(&self, id: &str, text: &str) -> Result<Turn> {
        let body = serde_json::json!({ "id": id, "text": text });
        self.call("assistant", Some(("POST", body)))
    }

    /// A request to the assistant, waiting a while if it's still running.
    pub fn turn(&self, id: &str) -> Result<Turn> {
        self.call(&format!("assistant/{id}"), None)
    }

    /// Takes back what a request changed.
    pub fn undo(&self, id: &str) -> Result<Turn> {
        self.call(
            &format!("assistant/{id}/undo"),
            Some(("POST", serde_json::json!({}))),
        )
    }

    /// Changes a to-do. `expect` is its text as last read.
    pub fn set_todo(
        &self,
        space: &str,
        page: &str,
        todo: &str,
        expect: &str,
        change: &TodoChange,
    ) -> Result<()> {
        let mut body = serde_json::json!(change);
        body["space"] = space.into();
        body["page"] = page.into();
        body["todo"] = todo.into();
        body["expect"] = expect.into();
        self.call::<serde_json::Value>("todos", Some(("PATCH", body)))?;
        Ok(())
    }

    /// Deletes a to-do only if its title and notes still match.
    pub fn delete_todo(
        &self,
        space: &str,
        page: &str,
        todo: &str,
        expect: &str,
        expect_notes: &str,
    ) -> Result<()> {
        let body = serde_json::json!({
            "space": space, "page": page, "todo": todo, "expect": expect, "under": true,
            "expectNotes": expect_notes,
        });
        self.call::<serde_json::Value>("todos/delete", Some(("POST", body)))?;
        Ok(())
    }

    /// Applies block edits, all or none, and returns the page as it is now.
    /// `title`, when given, renames the page too.
    pub fn edit(
        &self,
        space: &str,
        page: &str,
        edits: &[Edit],
        title: Option<&str>,
    ) -> Result<Page> {
        let mut body = serde_json::json!({ "edits": edits });
        if let Some(title) = title {
            body["title"] = title.into();
        }
        self.call(
            &format!("spaces/{space}/pages/{page}"),
            Some(("PATCH", body)),
        )
    }

    /// Creates a rich page headed by its title.
    pub fn create_page(&self, space: &str, path: &str, title: &str) -> Result<Page> {
        let body = serde_json::json!({
            "path": path,
            "title": title,
            "format": "rich",
            "markdown": format!("# {title}"),
        });
        self.call(&format!("spaces/{space}/pages"), Some(("POST", body)))
    }

    /// Moves a page, and the pages under it, to `path` in its Space, and
    /// renames it to `title` when given.
    pub fn move_page(
        &self,
        space: &str,
        page: &str,
        path: &str,
        title: Option<&str>,
    ) -> Result<Page> {
        let mut body = serde_json::json!({ "path": path });
        if let Some(title) = title {
            body["title"] = title.into();
        }
        self.call(
            &format!("spaces/{space}/pages/{page}"),
            Some(("PATCH", body)),
        )
    }

    /// Archives a page with the pages under it, or restores it with the
    /// pages archived with it.
    pub fn archive(&self, space: &str, page: &str, archived: bool) -> Result<Page> {
        self.call(
            &format!("spaces/{space}/pages/{page}"),
            Some(("PATCH", serde_json::json!({ "archived": archived }))),
        )
    }

    /// Converts a page to `simple` or `rich`. Without `force`, the server
    /// refuses a conversion to simple that would lose formatting.
    pub fn convert(&self, space: &str, page: &str, to: &str, force: bool) -> Result<Page> {
        self.call(
            &format!("spaces/{space}/pages/{page}"),
            Some(("PATCH", serde_json::json!({ "format": to, "force": force }))),
        )
    }

    /// Commits this person's pending edits in the Space now. Returns the
    /// commit, or `None` when there was nothing to commit.
    pub fn save_version(&self, space: &str) -> Result<Option<String>> {
        #[derive(Deserialize)]
        struct Saved {
            commit: Option<String>,
        }
        let saved: Saved = self.call(
            &format!("spaces/{space}/versions"),
            Some(("POST", serde_json::json!({}))),
        )?;
        Ok(saved.commit)
    }

    /// Uploads a file to the Space for this page and returns its attachment
    /// ID: the server hands out a signed upload URL, then takes the bytes.
    pub fn upload(
        &self,
        space: &str,
        page: &str,
        filename: &str,
        content_type: &str,
        bytes: Vec<u8>,
    ) -> Result<String> {
        #[derive(Deserialize)]
        #[serde(rename_all = "camelCase")]
        struct Upload {
            id: String,
            upload_url: String,
        }
        let body = serde_json::json!({
            "filename": filename,
            "contentType": content_type,
            "page": page,
        });
        let upload: Upload =
            self.call(&format!("spaces/{space}/attachments"), Some(("POST", body)))?;
        let response = self
            .http
            .put(&upload.upload_url)
            .header("content-type", content_type)
            .send(&bytes[..])
            .map_err(other)?;
        match response.status().as_u16() {
            201 => {
                // Seed the cache, so the image shows without a download.
                if let Some(path) = cache_path(space, &upload.id) {
                    if let Some(dir) = path.parent() {
                        std::fs::create_dir_all(dir).ok();
                    }
                    std::fs::write(&path, &bytes).ok();
                }
                Ok(upload.id)
            }
            413 => Err(Error::Other(
                "That file is too large (the limit is 100 MB).".into(),
            )),
            status => Err(Error::Other(format!("The upload failed: {status}"))),
        }
    }

    /// An attachment's bytes, from the disk cache or downloaded through a
    /// short-lived signed URL. Attachments never change, so the cache never
    /// goes stale.
    pub fn attachment(&self, space: &str, id: &str) -> Result<Vec<u8>> {
        let cached = cache_path(space, id);
        if let Some(bytes) = cached.as_ref().and_then(|p| std::fs::read(p).ok()) {
            return Ok(bytes);
        }
        #[derive(Deserialize)]
        #[serde(rename_all = "camelCase")]
        struct Attachment {
            download_url: String,
        }
        let att: Attachment = self.get(&format!("spaces/{space}/attachments/{id}"))?;
        let mut response = self.http.get(&att.download_url).call().map_err(other)?;
        if response.status().as_u16() != 200 {
            return Err(Error::Other(format!(
                "Downloading the attachment failed: {}",
                response.status()
            )));
        }
        let bytes = response
            .body_mut()
            .with_config()
            .limit(100 * 1024 * 1024)
            .read_to_vec()
            .map_err(other)?;
        if let Some(path) = cached {
            if let Some(dir) = path.parent() {
                std::fs::create_dir_all(dir).ok();
            }
            std::fs::write(&path, &bytes).ok();
        }
        Ok(bytes)
    }
}

/// Where an attachment is cached: `~/Library/Caches/education.outlearn.notes/attachments/<space>/<id>`.
fn cache_path(space: &str, id: &str) -> Option<std::path::PathBuf> {
    let safe = |s: &str| !s.is_empty() && s.chars().all(|c| c.is_ascii_alphanumeric() || c == '_');
    if !safe(space) || !safe(id) {
        return None;
    }
    let home = std::env::var_os("HOME")?;
    Some(
        std::path::PathBuf::from(home)
            .join("Library/Caches/education.outlearn.notes/attachments")
            .join(space)
            .join(id),
    )
}

/// A sign-in under way: the browser has `authorize` to open, and its answer
/// comes back on the redirect.
#[derive(Serialize, Deserialize)]
pub struct SignIn {
    pub authorize: String,
    server: String,
    client_id: String,
    redirect: String,
    state: String,
    verifier: String,
}

impl SignIn {
    /// Registers the app with the server.
    pub fn begin(server: &str, client_name: &str, redirect: &str) -> Result<SignIn> {
        let mut response = agent()
            .post(format!("{server}/register"))
            .send_json(serde_json::json!({
                "client_name": client_name,
                "redirect_uris": [redirect],
                "token_endpoint_auth_method": "none",
                "grant_types": ["authorization_code", "refresh_token"],
                "response_types": ["code"],
            }))
            .map_err(|e| unreachable(server, e))?;
        if !response.status().is_success() {
            return Err(Error::Other(format!(
                "Registering the app failed: {}",
                response.status()
            )));
        }
        #[derive(Deserialize)]
        struct Registered {
            client_id: String,
        }
        let client_id = response
            .body_mut()
            .read_json::<Registered>()
            .map_err(other)?
            .client_id;

        let verifier = random_token();
        let challenge = URL_SAFE_NO_PAD.encode(Sha256::digest(verifier.as_bytes()));
        let state = random_token();
        let authorize = url::Url::parse_with_params(
            &format!("{server}/authorize"),
            [
                ("response_type", "code"),
                ("client_id", client_id.as_str()),
                ("redirect_uri", redirect),
                ("state", state.as_str()),
                ("code_challenge", challenge.as_str()),
                ("code_challenge_method", "S256"),
                ("resource", format!("{server}/mcp").as_str()),
                ("scope", "guillam:personal"),
            ],
        )
        .map_err(other)?;
        Ok(SignIn {
            authorize: authorize.into(),
            server: server.into(),
            client_id,
            redirect: redirect.into(),
            state,
            verifier,
        })
    }

    /// Keeps this in the Keychain, so the answer still counts if the app is
    /// closed while the person is in the browser or fetching a code.
    pub fn keep(&self) {
        let bytes = serde_json::to_vec(self).expect("serializes");
        if let Err(e) = Credentials::system().write(PENDING_SERVICE, &self.server, &bytes) {
            eprintln!("notes: couldn't keep the sign-in under way: {e:?}");
        }
    }

    /// The sign-in kept, if the browser hasn't answered it.
    pub fn kept() -> Option<SignIn> {
        let found = Credentials::system().read(PENDING_SERVICE).ok()??;
        serde_json::from_slice(found.secret()).ok()
    }

    pub fn forget() {
        Credentials::system().delete(PENDING_SERVICE).ok();
    }

    /// The code in a redirect's URL; `None` if it isn't one.
    pub fn code(&self, url: &str) -> Option<Result<String>> {
        parse_callback(url, &self.state)
    }

    /// Exchanges the code for a session, and keeps it in the Keychain.
    pub fn finish(&self, code: &str) -> Result<Api> {
        let api = Api::new(
            self.server.clone(),
            self.client_id.clone(),
            Tokens {
                access: None,
                refresh: None,
            },
        );
        let mut response = api
            .http
            .post(format!("{}/token", self.server))
            .send_form([
                ("grant_type", "authorization_code"),
                ("code", code),
                ("redirect_uri", self.redirect.as_str()),
                ("client_id", self.client_id.as_str()),
                ("code_verifier", self.verifier.as_str()),
                ("resource", api.resource().as_str()),
            ])
            .map_err(|e| unreachable(&self.server, e))?;
        if !response.status().is_success() {
            let body = response.body_mut().read_to_string().unwrap_or_default();
            return Err(Error::Other(format!(
                "Signing in failed: {} {body}",
                response.status()
            )));
        }
        let tokens: TokenResponse = response.body_mut().read_json().map_err(other)?;
        api.keep(tokens);
        Ok(api)
    }
}

/// An ID for something new, as the server takes them: 12 of a-z and 0-9.
pub fn todo_id() -> String {
    const LETTERS: &[u8; 32] = b"abcdefghijklmnopqrstuvwxyz012345";
    let mut bytes = [0u8; 12];
    getrandom::fill(&mut bytes).expect("the OS has randomness");
    bytes
        .map(|b| LETTERS[b as usize % 32] as char)
        .iter()
        .collect()
}

pub fn random_token() -> String {
    let mut bytes = [0u8; 32];
    getrandom::fill(&mut bytes).expect("the OS has randomness");
    URL_SAFE_NO_PAD.encode(bytes)
}

/// Serves the loopback redirect until it brings this sign-in's code.
fn wait_for_code(listener: &TcpListener, sign_in: &SignIn) -> Result<String> {
    listener.set_nonblocking(true).map_err(other)?;
    let deadline = Instant::now() + SIGN_IN_TIMEOUT;
    loop {
        if Instant::now() > deadline {
            return Err(Error::Other("Signing in took too long. Try again.".into()));
        }
        let mut stream = match listener.accept() {
            Ok((stream, _)) => stream,
            Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                std::thread::sleep(Duration::from_millis(100));
                continue;
            }
            Err(e) => return Err(other(e)),
        };
        stream.set_nonblocking(false).ok();
        stream.set_read_timeout(Some(Duration::from_secs(5))).ok();
        let mut buf = [0u8; 8192];
        let n = stream.read(&mut buf).unwrap_or(0);
        let request = String::from_utf8_lossy(&buf[..n]);
        let target = request.split_whitespace().nth(1).unwrap_or("/");
        let outcome = sign_in.code(&format!("http://127.0.0.1{target}"));
        let (status, message) = match &outcome {
            None => ("404 Not Found", "Not found."),
            Some(Ok(_)) => ("200 OK", "You're signed in. Return to Guillam."),
            Some(Err(_)) => (
                "400 Bad Request",
                "Signing in didn't finish. Return to Guillam and try again.",
            ),
        };
        let body = format!(
            "<!doctype html><meta charset=utf-8><title>Guillam</title><body style=\"font:16px system-ui;margin:20vh auto;max-width:28rem\"><p>{message}</p>"
        );
        let _ = write!(
            stream,
            "HTTP/1.1 {status}\r\ncontent-type: text/html; charset=utf-8\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{body}",
            body.len()
        );
        if let Some(outcome) = outcome {
            return outcome;
        }
    }
}

/// The code from a redirect to `/callback`, or `None` for any other path
/// (a browser's favicon request). A redirect for another sign-in (a
/// different `state`) is an error.
fn parse_callback(url: &str, state: &str) -> Option<Result<String>> {
    let url = url::Url::parse(url).ok()?;
    if url.path() != "/callback" {
        return None;
    }
    let get = |key: &str| {
        url.query_pairs()
            .find(|(k, _)| k == key)
            .map(|(_, v)| v.into_owned())
    };
    if get("state").as_deref() != Some(state) {
        return Some(Err(Error::Other(
            "The sign-in answer didn't match this sign-in.".into(),
        )));
    }
    if let Some(error) = get("error") {
        let message = if error == "access_denied" {
            "Sign-in was denied.".to_string()
        } else {
            format!("Signing in failed: {error}")
        };
        return Some(Err(Error::Other(message)));
    }
    Some(get("code").ok_or_else(|| Error::Other("The sign-in answer had no code.".into())))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_callback_takes_only_this_sign_ins_code() {
        assert_eq!(
            parse_callback(
                "http://127.0.0.1:9/callback?code=u%3Ag%3Asecret&state=s1",
                "s1"
            ),
            Some(Ok("u:g:secret".into()))
        );
        assert!(matches!(
            parse_callback("http://127.0.0.1:9/callback?code=c&state=other", "s1"),
            Some(Err(_))
        ));
        assert_eq!(
            parse_callback(
                "http://127.0.0.1:9/callback?error=access_denied&state=s1",
                "s1"
            ),
            Some(Err(Error::Other("Sign-in was denied.".into())))
        );
        assert_eq!(
            parse_callback("education.outlearn.notes:/callback?code=c&state=s1", "s1"),
            Some(Ok("c".into()))
        );
        assert_eq!(parse_callback("http://127.0.0.1:9/favicon.ico", "s1"), None);
    }

    #[test]
    fn server_urls_are_origins_on_https_or_local_http() {
        assert_eq!(
            normalize_server(" https://notes.example.com/mcp/ "),
            Ok("https://notes.example.com".into())
        );
        assert_eq!(
            normalize_server("http://localhost:5173"),
            Ok("http://localhost:5173".into())
        );
        assert!(normalize_server("http://notes.example.com").is_err());
        assert!(normalize_server("notes").is_err());
        assert!(normalize_server("  ").is_err_and(|e| e.starts_with("Type your")));
    }
}
