//! `loremaster serve`: the MCP server and the proposal endpoints over local HTTP.
//!
//! The server listens on 127.0.0.1 only. Endpoints:
//!
//! | Method and path | What it does |
//! | --- | --- |
//! | `POST /mcp` | One MCP JSON-RPC message. The reply is JSON (streamable HTTP without streams). |
//! | `GET /proposals` | All open proposals, each checked against the project now. |
//! | `GET /proposals/<id>` | One proposal, checked. |
//! | `POST /proposals/<id>/accept` | Write the proposal into the project files. Body: `{ "applied": true }` when the editor wrote the change itself, `{ "force": true }` to write a stale proposal. |
//! | `POST /proposals/<id>/reject` | Remove the proposal. Body: `{ "note": "why" }`, optional. |
//! | `POST /jobs` | Start a job: `{ "task": "imagine_exit", "args": { "room": "shore", "direction": "down" }, "state": { ... } }`. |
//! | `GET /jobs`, `GET /jobs/<id>` | The jobs, with status, progress events, result and proposals. |
//! | `POST /jobs/<id>/cancel` | Stop a running job. |
//! | `POST /bootstrap` | Start a new story from an idea: `{ "title": "...", "idea": "...", "rooms": 3 }`. Writes the new story, then starts a `seed_story` job. 409 when the folder has a story. |
//! | `GET /story` | The served story: `{ "id": "served-...", "files": [{ "path", "text" }] }`. The `id` is the same for each start on the same folder. The editor opens this story first. |
//! | `POST /story/files` | Save edits into the folder: `{ "id": "served-...", "changes": [{ "path", "text", "base" }] }`. `text: null` removes the file; `base` is the text before the edit, `null` for a new file. 409 when a file on disk is not `base`, or when `id` is another story; then nothing is written. |
//! | `GET /story/media/<path>` | An image or a sound of the story, for example `/story/media/assets/bell.wav`. |
//! | `GET /story/events` | Server-Sent Events for live reload: an event `files` with all story files (`[{ "path", "text" }]`) at the start and after each change, or `story-error` (`{ "error": "..." }`) when the folder cannot be read. At most 8 streams at once; more get 503. |
//! | `GET /health` | `{ "loremaster": "<version>", "ui": true }`. The editor uses it to find the server. |
//!
//! Each endpoint is also at `/api/...`, for example `GET /api/proposals`. With the
//! feature `embed-ui`, all other `GET` paths give the web editor.
//!
//! A web page on any other site must not use these endpoints. So the server
//! accepts a request with an `Origin` header only from `localhost`,
//! `127.0.0.1` or an origin in `--allow-origin`, and a `POST` only with
//! `Content-Type: application/json`, which makes a browser ask first (CORS preflight).

use crate::jobs::{Agent, Jobs};
use crate::{FileEdit, Refusal, Server};
use loremaster_tools::{render_prompt, render_prompt_with_context, sha256};
use serde_json::{Value, json};
use std::io::{self, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Duration;
use tiny_http::{Header, Method, Request, Response};

/// The port when the command line gives none.
pub const DEFAULT_PORT: u16 = 4710;

/// How `loremaster serve` runs.
#[derive(Debug, Clone)]
pub struct Options {
    pub port: u16,
    /// More origins that may call the endpoints, for example `https://sunsided.github.io`.
    pub allow_origins: Vec<String>,
    /// Open the web editor in the browser. Only with the feature `embed-ui`.
    pub open: bool,
}

impl Default for Options {
    fn default() -> Self {
        Self {
            port: DEFAULT_PORT,
            allow_origins: Vec::new(),
            open: true,
        }
    }
}

/// True when the binary has the web editor in it (the feature `embed-ui`).
pub const HAS_UI: bool = cfg!(feature = "embed-ui");

/// The web editor on GitHub Pages, for a binary without the feature `embed-ui`.
pub const HOSTED_EDITOR: &str = "https://sunsided.github.io/loremaster/";

/// Serve the project in `root` on `127.0.0.1:<port>` until the process stops.
pub fn serve_http(root: &Path, options: &Options) -> io::Result<()> {
    let port = options.port;
    let mut server = Server::new(root.to_path_buf())?;
    let mut jobs = Jobs::new(Agent::from_env(), &format!("http://127.0.0.1:{port}/mcp"));
    let http = tiny_http::Server::http(("127.0.0.1", port)).map_err(io::Error::other)?;
    let url = format!("http://127.0.0.1:{port}/");
    eprintln!(
        "loremaster: serving {} on {url} (MCP at /mcp)",
        root.display()
    );
    if HAS_UI {
        eprintln!("loremaster: the editor is at {url}");
        if options.open {
            open_browser(&url);
        }
    } else {
        eprintln!(
            "loremaster: this binary has no editor. Use the hosted editor at {HOSTED_EDITOR} \
             and start the server with `--allow-origin {}`.",
            origin_of(HOSTED_EDITOR).unwrap_or_default()
        );
    }
    for request in http.incoming_requests() {
        handle(&mut server, &mut jobs, &options.allow_origins, request);
    }
    Ok(())
}

/// Open `url` in the default browser. A failure only prints a note.
fn open_browser(url: &str) {
    let program = if cfg!(target_os = "macos") {
        ("open", vec![url])
    } else if cfg!(windows) {
        ("cmd", vec!["/C", "start", "", url])
    } else {
        ("xdg-open", vec![url])
    };
    if std::process::Command::new(program.0)
        .args(program.1)
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .spawn()
        .is_err()
    {
        eprintln!("loremaster: open {url} in your browser");
    }
}

fn handle(server: &mut Server, jobs: &mut Jobs, allowed: &[String], mut request: Request) {
    let origin = header(&request, "Origin");
    if let Some(o) = &origin
        && !local_origin(o)
        && !allowed.iter().any(|a| a == o)
    {
        let _ = request.respond(Response::from_string("Forbidden origin").with_status_code(403));
        return;
    }
    let cors = |r: Response<io::Cursor<Vec<u8>>>| match &origin {
        Some(o) => r
            .with_header(h("Access-Control-Allow-Origin", o))
            .with_header(h("Vary", "Origin")),
        None => r,
    };
    if *request.method() == Method::Options {
        let r = Response::from_data(Vec::new())
            .with_status_code(204)
            .with_header(h("Access-Control-Allow-Methods", "GET, POST, OPTIONS"))
            .with_header(h(
                "Access-Control-Allow-Headers",
                "Content-Type, Mcp-Session-Id, Mcp-Protocol-Version",
            ));
        let _ = request.respond(cors(r));
        return;
    }
    let is_post = *request.method() == Method::Post;
    if is_post
        && !header(&request, "Content-Type").is_some_and(|c| c.starts_with("application/json"))
    {
        let _ = request.respond(cors(error(415, "Use Content-Type: application/json.")));
        return;
    }
    let mut body = String::new();
    if is_post && request.as_reader().read_to_string(&mut body).is_err() {
        let _ = request.respond(cors(error(400, "The body is not UTF-8.")));
        return;
    }
    let url = request.url().to_string();
    let path = url.split('?').next().unwrap_or_default();
    let mut parts: Vec<&str> = path.trim_matches('/').split('/').collect();
    let api = parts.first() == Some(&"api");
    if api {
        parts.remove(0);
    }
    if *request.method() == Method::Get && parts == ["story", "events"] {
        match StreamSlot::take() {
            Some(slot) => story_events(server.root().to_path_buf(), origin, request, slot),
            None => {
                let _ = request.respond(cors(error(503, "Too many open story streams.")));
            }
        }
        return;
    }
    let response = match (is_post, parts.as_slice()) {
        (false, ["health"]) => ok(json!({ "loremaster": env!("CARGO_PKG_VERSION"), "ui": HAS_UI })),
        (false, ["story"]) => match crate::read_sorted(server.root()) {
            Ok(files) => ok(json!({ "id": story_id(server.root()), "files": files })),
            Err(e) => error(500, &e.to_string()),
        },
        (true, ["story", "files"]) => match save_story(server, &body) {
            Ok(()) => ok(json!({ "saved": true })),
            Err(r) => r,
        },
        (false, ["story", "media", file @ ..]) => match media(server.root(), &file.join("/")) {
            Some((bytes, kind)) => Response::from_data(bytes)
                .with_header(h("Content-Type", kind))
                .with_header(h("X-Content-Type-Options", "nosniff"))
                .with_header(h("Cache-Control", "no-cache"))
                // An SVG opened as a page must not run scripts with the rights of the editor.
                .with_header(h("Content-Security-Policy", "sandbox")),
            None => error(404, "Not found."),
        },
        (true, ["mcp"]) => match server.handle_line(&body) {
            Some(reply) => ok(reply),
            None => Response::from_data(Vec::new()).with_status_code(202),
        },
        (false, ["proposals"]) => {
            server.refresh();
            let ws = server.workspace();
            let views: Vec<Value> = ws
                .proposals()
                .filter_map(|p| ws.view_proposal(&p.id).ok())
                .map(|v| serde_json::to_value(v).unwrap_or(Value::Null))
                .collect();
            ok(json!(views))
        }
        (false, ["proposals", id]) => {
            server.refresh();
            match server.workspace().view_proposal(id) {
                Ok(v) => ok(serde_json::to_value(v).unwrap_or(Value::Null)),
                Err(e) => error(404, &e.0),
            }
        }
        (true, ["proposals", id, "accept"]) => {
            match server.accept(id, flag(&body, "applied"), flag(&body, "force")) {
                Ok(files) => ok(json!({ "accepted": id, "files": files })),
                Err(e) => refused(&e),
            }
        }
        (true, ["proposals", id, "reject"]) => {
            let note: Option<String> = serde_json::from_str::<Value>(&body)
                .ok()
                .and_then(|v| v.get("note")?.as_str().map(str::to_string));
            match server.reject(id, note.as_deref()) {
                Ok(()) => ok(json!({ "rejected": id })),
                Err(e) => refused(&e),
            }
        }
        (true, ["bootstrap"]) => match bootstrap(server, jobs, &body) {
            Ok(id) => ok(json!({ "id": id })).with_status_code(202),
            Err((status, e)) => error(status, &e),
        },
        (true, ["jobs"]) => match start_job(server, jobs, &body) {
            Ok(id) => ok(json!({ "id": id })).with_status_code(202),
            Err(e) => error(400, &e),
        },
        (false, ["jobs"]) => ok(serde_json::to_value(jobs.list()).unwrap_or(Value::Null)),
        (false, ["jobs", id]) => match jobs.get(id) {
            Some(j) => ok(serde_json::to_value(j).unwrap_or(Value::Null)),
            None => error(404, "There is no such job."),
        },
        (true, ["jobs", id, "cancel"]) => match jobs.cancel(id) {
            true => ok(json!({ "cancelled": id })),
            false => error(404, "There is no running job with this id."),
        },
        #[cfg(feature = "embed-ui")]
        (false, _) if !api => match crate::ui::file(path) {
            Some((bytes, kind)) => {
                Response::from_data(bytes.to_vec()).with_header(h("Content-Type", kind))
            }
            None => error(404, "Not found."),
        },
        _ => error(404, "Not found."),
    };
    let _ = request.respond(cors(response));
}

/// A name for the story in `root`. The editor keeps a working copy under it, and
/// all folders share one browser origin, so it must differ for each folder.
fn story_id(root: &Path) -> String {
    let full = std::fs::canonicalize(root).unwrap_or_else(|_| root.to_path_buf());
    format!("served-{:.16}", sha256(&full.to_string_lossy()))
}

/// `POST /story/files`: save edits, only into the story that the editor has open.
fn save_story(server: &mut Server, body: &str) -> Result<(), Response<io::Cursor<Vec<u8>>>> {
    #[derive(serde::Deserialize)]
    struct Save {
        id: String,
        changes: Vec<FileEdit>,
    }
    let save: Save =
        serde_json::from_str(body).map_err(|e| error(400, &format!("Bad request: {e}")))?;
    if save.id != story_id(server.root()) {
        return Err(error(
            409,
            "loremaster serve has another story now. Reload the page.",
        ));
    }
    server.save(&save.changes).map_err(|e| refused(&e))
}

/// A media file of the story, with its content type. `path` is as in the URL.
fn media(root: &Path, path: &str) -> Option<(Vec<u8>, &'static str)> {
    let path = percent_decode(path)?;
    let kind = match Path::new(&path)
        .extension()?
        .to_str()?
        .to_ascii_lowercase()
        .as_str()
    {
        "svg" => "image/svg+xml",
        "png" => "image/png",
        "jpg" | "jpeg" => "image/jpeg",
        "webp" => "image/webp",
        "wav" => "audio/wav",
        "ogg" => "audio/ogg",
        "mp3" => "audio/mpeg",
        _ => return None,
    };
    if !loremaster_project::safe_asset_path(&path) {
        return None;
    }
    Some((std::fs::read(root.join(path)).ok()?, kind))
}

/// `a%20b` gives `a b`. None for a bad escape or text that is not UTF-8.
fn percent_decode(text: &str) -> Option<String> {
    let mut parts = text.split('%');
    let mut out = parts.next()?.as_bytes().to_vec();
    for part in parts {
        out.push(u8::from_str_radix(part.get(..2)?, 16).ok()?);
        out.extend_from_slice(&part.as_bytes()[2..]);
    }
    String::from_utf8(out).ok()
}

/// How often a `GET /story/events` stream reads the project folder.
const STORY_POLL: Duration = Duration::from_millis(500);

/// A comment line this often, so that the stream of a closed page ends.
const KEEPALIVE: Duration = Duration::from_secs(15);

/// At most this many `GET /story/events` streams at once: each has a thread
/// and reads the folder, and a page that stops reading keeps its thread.
const MAX_STREAMS: usize = 8;

static OPEN_STREAMS: AtomicUsize = AtomicUsize::new(0);

/// One of the [`MAX_STREAMS`] places, given back on drop.
struct StreamSlot;

impl StreamSlot {
    fn take() -> Option<Self> {
        let open = OPEN_STREAMS.fetch_add(1, Ordering::SeqCst);
        if open < MAX_STREAMS {
            Some(Self)
        } else {
            OPEN_STREAMS.fetch_sub(1, Ordering::SeqCst);
            None
        }
    }
}

impl Drop for StreamSlot {
    fn drop(&mut self) {
        OPEN_STREAMS.fetch_sub(1, Ordering::SeqCst);
    }
}

/// `GET /story/events`: stream the story files to a running game, in a thread
/// of its own, so that the other endpoints keep answering. The thread ends
/// when a write fails because the page is gone. When no thread can start, the
/// request is dropped, which answers 500.
fn story_events(root: PathBuf, origin: Option<String>, request: Request, slot: StreamSlot) {
    let _ = std::thread::Builder::new().name("story-events".into()).spawn(move || {
        let _slot = slot;
        let mut out = request.into_writer();
        let mut head = String::from(
            "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nCache-Control: no-cache\r\nConnection: close\r\n",
        );
        if let Some(o) = &origin {
            head += &format!("Access-Control-Allow-Origin: {o}\r\nVary: Origin\r\n");
        }
        head += "\r\n";
        let mut last = None;
        let mut quiet = Duration::ZERO;
        let mut chunk = head;
        loop {
            // shortcut: re-reads all files per poll, like LiveStory; switch to notify if stories get large
            let read = crate::read_sorted(&root).map_err(|e| e.to_string());
            if last.as_ref() != Some(&read) {
                chunk += &match &read {
                    Ok(files) => format!("event: files\ndata: {}\n\n", json!(files)),
                    // Not `error`: EventSource fires that name itself when the connection drops.
                    Err(e) => format!("event: story-error\ndata: {}\n\n", json!({ "error": e })),
                };
                last = Some(read);
            } else if quiet >= KEEPALIVE {
                chunk += ":\n\n";
            }
            if !chunk.is_empty() {
                if out
                    .write_all(chunk.as_bytes())
                    .and_then(|()| out.flush())
                    .is_err()
                {
                    return;
                }
                chunk.clear();
                quiet = Duration::ZERO;
            }
            std::thread::sleep(STORY_POLL);
            quiet += STORY_POLL;
        }
    });
}

/// Start a job from a body `{ "task": "imagine_exit", "args": { ... }, "state": { ... } }`.
/// With `state` (the editor's save), the job plays in its own session from that state.
fn start_job(server: &mut Server, jobs: &mut Jobs, body: &str) -> Result<String, String> {
    let req: Value =
        serde_json::from_str(body).map_err(|e| format!("The body is not JSON: {e}"))?;
    let task = req
        .get("task")
        .and_then(Value::as_str)
        .ok_or("The body needs `task`.")?;
    let mut args = req.get("args").cloned().unwrap_or_else(|| json!({}));
    if !args.is_object() {
        return Err("`args` must be an object.".into());
    }
    let state = req.get("state");
    let session = format!("job-{}", jobs.next_id());
    if state.is_some() {
        args["session"] = json!(session);
    }
    if matches!(task, "imagine_exit" | "seed_story") && args.get("rejected").is_none() {
        let rejected = server.rejected(20);
        if !rejected.is_empty() {
            args["rejected"] = json!(rejected.join("\n"));
        }
    }
    let model = req.get("model").and_then(Value::as_str);
    // Check the task and its arguments first, so that a bad request leaves no session behind.
    render_prompt(task, &args).map_err(|e| e.0)?;
    if let Some(state) = state {
        server.call_tool(
            "session_start",
            json!({ "session": session, "state": state }),
        )?;
    }
    // The server gives the context in the prompt: that saves the agent several turns.
    let context = server.prompt_context(task, &args);
    let prompt = render_prompt_with_context(task, &args, Some(&context)).map_err(|e| e.0)?;
    jobs.start(task, args, &prompt, model).inspect_err(|_| {
        if state.is_some() {
            server.end_session(&session);
        }
    })
}

/// `POST /bootstrap`: write a new story with the title, then start `seed_story` with the idea.
fn bootstrap(server: &mut Server, jobs: &mut Jobs, body: &str) -> Result<String, (u16, String)> {
    let req: Value =
        serde_json::from_str(body).map_err(|e| (400, format!("The body is not JSON: {e}")))?;
    let text = |k: &str| {
        req.get(k)
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
    };
    let idea = text("idea").ok_or((400, "The body needs `idea`.".to_string()))?;
    server
        .bootstrap(text("title").unwrap_or("Untitled"))
        .map_err(|e| match e {
            Refusal::Conflict(m) => (409, m),
            other => (500, other.to_string()),
        })?;
    let mut args = json!({ "idea": idea });
    if let Some(rooms) = req.get("rooms").and_then(Value::as_u64) {
        args["rooms"] = json!(rooms.to_string());
    }
    let mut job = json!({ "task": "seed_story", "args": args });
    if let Some(model) = text("model") {
        job["model"] = json!(model);
    }
    start_job(server, jobs, &job.to_string()).map_err(|e| (400, e))
}

/// A boolean field of a JSON body; false when the body or the field is missing.
fn flag(body: &str, name: &str) -> bool {
    serde_json::from_str::<Value>(body)
        .ok()
        .and_then(|v| v.get(name)?.as_bool())
        .unwrap_or(false)
}

/// The origin of a URL as a browser sends it in `Origin`: scheme, host and port, no path.
/// `https://example.com/app/` gives `https://example.com`. None when there is no `http` or `https` scheme or no host.
pub fn origin_of(url: &str) -> Option<String> {
    let (scheme, rest) = url.trim().split_once("://")?;
    let scheme = scheme.to_ascii_lowercase();
    let host = rest.split(['/', '?', '#']).next().unwrap_or_default();
    (matches!(scheme.as_str(), "http" | "https") && !host.is_empty() && !host.contains('@'))
        .then(|| format!("{scheme}://{}", host.to_ascii_lowercase()))
}

/// True for `http://localhost`, `http://127.0.0.1` and `http://[::1]` on any port.
fn local_origin(origin: &str) -> bool {
    let Some(rest) = origin.strip_prefix("http://") else {
        return false;
    };
    let host = match rest.strip_prefix('[') {
        Some(v6) => v6.split(']').next().map(|h| format!("[{h}]")),
        None => rest.split(':').next().map(str::to_string),
    };
    matches!(host.as_deref(), Some("localhost" | "127.0.0.1" | "[::1]"))
}

fn header(request: &Request, name: &'static str) -> Option<String> {
    request
        .headers()
        .iter()
        .find(|hd| hd.field.equiv(name))
        .map(|hd| hd.value.to_string())
}

fn h(name: &str, value: &str) -> Header {
    Header::from_bytes(name.as_bytes(), value.as_bytes()).expect("valid header")
}

fn ok(value: Value) -> Response<io::Cursor<Vec<u8>>> {
    Response::from_string(value.to_string()).with_header(h("Content-Type", "application/json"))
}

fn refused(r: &Refusal) -> Response<io::Cursor<Vec<u8>>> {
    let status = match r {
        Refusal::NotFound(_) => 404,
        Refusal::Conflict(_) => 409,
        Refusal::Io(_) => 500,
    };
    error(status, &r.to_string())
}

fn error(status: u16, message: &str) -> Response<io::Cursor<Vec<u8>>> {
    Response::from_string(json!({ "error": message }).to_string())
        .with_status_code(status)
        .with_header(h("Content-Type", "application/json"))
}

#[cfg(test)]
mod tests {
    use super::{handle, local_origin, origin_of};
    use crate::Server;
    use crate::jobs::{Agent, Jobs};
    use std::io::{BufRead, BufReader, Write};

    /// The data of the next event `name` on an SSE stream.
    fn next_event(lines: &mut impl BufRead, name: &str) -> String {
        let mut event = String::new();
        loop {
            let mut line = String::new();
            assert!(lines.read_line(&mut line).unwrap() > 0, "the stream ended");
            let line = line.trim_end();
            if let Some(e) = line.strip_prefix("event: ") {
                event = e.to_string();
            } else if let Some(data) = line.strip_prefix("data: ")
                && event == name
            {
                return data.to_string();
            }
        }
    }

    #[test]
    fn story_events_stream_the_files_and_each_change() {
        let dir =
            std::env::temp_dir().join(format!("loremaster-story-events-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        for f in loremaster_project::scaffold("Events") {
            let path = dir.join(&f.path);
            std::fs::create_dir_all(path.parent().unwrap()).unwrap();
            std::fs::write(path, f.text).unwrap();
        }
        let http = tiny_http::Server::http("127.0.0.1:0").unwrap();
        let addr = http.server_addr().to_ip().unwrap();
        let root = dir.clone();
        std::thread::spawn(move || {
            let mut server = Server::new(root).unwrap();
            let mut jobs = Jobs::new(Agent::from_env(), "http://127.0.0.1/mcp");
            for request in http.incoming_requests() {
                handle(&mut server, &mut jobs, &[], request);
            }
        });

        let mut stream = std::net::TcpStream::connect(addr).unwrap();
        stream
            .set_read_timeout(Some(std::time::Duration::from_secs(10)))
            .unwrap();
        write!(
            stream,
            "GET /api/story/events HTTP/1.1\r\nHost: x\r\nOrigin: http://localhost:8080\r\n\r\n"
        )
        .unwrap();
        let mut lines = BufReader::new(stream.try_clone().unwrap());
        let mut head = String::new();
        while !head.ends_with("\r\n\r\n") {
            assert!(lines.read_line(&mut head).unwrap() > 0);
        }
        assert!(head.contains("text/event-stream"), "{head}");
        assert!(
            head.contains("Access-Control-Allow-Origin: http://localhost:8080"),
            "{head}"
        );
        let first: Vec<loremaster_project::SourceFile> =
            serde_json::from_str(&next_event(&mut lines, "files")).unwrap();
        assert!(first.iter().any(|f| f.path == "story.yaml"), "{first:?}");

        // The editor reads the same files in one request.
        let mut story = std::net::TcpStream::connect(addr).unwrap();
        write!(
            story,
            "GET /api/story HTTP/1.1\r\nHost: x\r\nConnection: close\r\n\r\n"
        )
        .unwrap();
        let mut reply = String::new();
        std::io::Read::read_to_string(&mut story, &mut reply).unwrap();
        assert!(reply.contains(&super::story_id(&dir)), "{reply}");
        assert!(reply.contains("story.yaml"), "{reply}");
        assert_ne!(
            super::story_id(&dir),
            super::story_id(&std::env::temp_dir())
        );

        // The other endpoints still answer while the stream is open.
        let mut health = std::net::TcpStream::connect(addr).unwrap();
        write!(
            health,
            "GET /health HTTP/1.1\r\nHost: x\r\nConnection: close\r\n\r\n"
        )
        .unwrap();
        let mut reply = String::new();
        std::io::Read::read_to_string(&mut health, &mut reply).unwrap();
        assert!(reply.contains("loremaster"), "{reply}");

        std::fs::write(dir.join("extra.yaml"), "# changed\n").unwrap();
        let second: Vec<loremaster_project::SourceFile> =
            serde_json::from_str(&next_event(&mut lines, "files")).unwrap();
        assert!(second.iter().any(|f| f.path == "extra.yaml"), "{second:?}");

        std::fs::remove_dir_all(&dir).unwrap();
        let failed: serde_json::Value =
            serde_json::from_str(&next_event(&mut lines, "story-error")).unwrap();
        assert!(failed["error"].is_string(), "{failed}");

        // A page on another site gets no stream.
        let mut foreign = std::net::TcpStream::connect(addr).unwrap();
        write!(foreign, "GET /api/story/events HTTP/1.1\r\nHost: x\r\nOrigin: https://evil.example\r\nConnection: close\r\n\r\n").unwrap();
        let mut reply = String::new();
        std::io::Read::read_to_string(&mut foreign, &mut reply).unwrap();
        assert!(reply.starts_with("HTTP/1.1 403"), "{reply}");
        assert!(!reply.contains("text/event-stream"), "{reply}");
    }

    #[test]
    fn save_writes_only_story_files_that_did_not_change() {
        let dir = std::env::temp_dir().join(format!("loremaster-save-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(dir.join("assets")).unwrap();
        std::fs::write(dir.join("story.yaml"), "one\n").unwrap();
        std::fs::write(dir.join("assets/a b.svg"), "<svg/>").unwrap();
        let mut server = Server::new(dir.clone()).unwrap();
        let id = super::story_id(&dir);
        let mut save = |id: &str, changes: serde_json::Value| {
            let body = serde_json::json!({ "id": id, "changes": changes }).to_string();
            super::save_story(&mut server, &body)
                .map_err(|r| r.status_code().0)
                .err()
        };
        let read = |f: &str| std::fs::read_to_string(dir.join(f)).ok();
        use serde_json::json;

        let edit = json!([
            { "path": "story.yaml", "text": "two\n", "base": "one\n" },
            { "path": "rooms/new.yaml", "text": "x\n", "base": null },
        ]);
        assert_eq!(save("served-other", edit.clone()), Some(409));
        assert_eq!(read("story.yaml").as_deref(), Some("one\n"));
        assert_eq!(save(&id, edit), None);
        assert_eq!(read("story.yaml").as_deref(), Some("two\n"));
        assert_eq!(read("rooms/new.yaml").as_deref(), Some("x\n"));

        // One stale file refuses all changes.
        let stale = json!([
            { "path": "rooms/new.yaml", "text": "y\n", "base": "x\n" },
            { "path": "story.yaml", "text": "three\n", "base": "one\n" },
        ]);
        assert_eq!(save(&id, stale), Some(409));
        assert_eq!(read("rooms/new.yaml").as_deref(), Some("x\n"));

        // No `text` is a bad request, not a removal.
        let missing = json!([{ "path": "story.yaml", "base": "two\n" }]);
        assert_eq!(save(&id, missing), Some(400));
        for path in ["../out.yaml", "/tmp/out.yaml", "assets/a b.svg", "build.rs"] {
            let bad = json!([{ "path": path, "text": "x", "base": null }]);
            assert_eq!(save(&id, bad), Some(409), "{path}");
        }
        let remove = json!([{ "path": "rooms/new.yaml", "text": null, "base": "x\n" }]);
        assert_eq!(save(&id, remove), None);
        assert_eq!(read("rooms/new.yaml"), None);

        let media = |p: &str| super::media(&dir, p).map(|(_, kind)| kind);
        assert_eq!(media("assets/a%20b.svg"), Some("image/svg+xml"));
        assert_eq!(media("assets/%2e%2e/%2e%2e/x.svg"), None);
        assert_eq!(media("story.yaml"), None);
        assert_eq!(media("assets/a%2"), None);
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn origin_of_drops_the_path() {
        for (url, origin) in [
            (
                "https://sunsided.github.io/loremaster/",
                "https://sunsided.github.io",
            ),
            ("https://example.com", "https://example.com"),
            (
                "HTTPS://Example.com:8443/app?x=1",
                "https://example.com:8443",
            ),
            ("http://[::1]:5173/", "http://[::1]:5173"),
        ] {
            assert_eq!(origin_of(url).as_deref(), Some(origin), "{url}");
        }
        for url in [
            "example.com",
            "ftp://example.com",
            "https://",
            "https://user@evil.example",
        ] {
            assert_eq!(origin_of(url), None, "{url}");
        }
    }

    #[test]
    fn only_local_origins_pass() {
        for o in [
            "http://localhost:5173",
            "http://127.0.0.1",
            "http://[::1]:8080",
        ] {
            assert!(local_origin(o), "{o}");
        }
        for o in [
            "https://evil.example",
            "http://localhost.evil.example",
            "http://127.0.0.1.evil.example:80",
            "null",
        ] {
            assert!(!local_origin(o), "{o}");
        }
    }
}
