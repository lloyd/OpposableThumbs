//! The node's HTTP endpoint: the WebSocket transport at `/ws` and a live web
//! UI with no JavaScript (rule 1).  It speaks to the node only through
//! [`Connect`], so it depends on `thumbs-proto` and nothing else from the
//! engine (rule 3).

mod clock;
mod md;
mod render;

use std::convert::Infallible;
use std::net::SocketAddr;
use std::sync::Arc;
use std::time::Duration;

use axum::Router;
use axum::body::Body;
use axum::extract::ws::{Message, WebSocket, WebSocketUpgrade};
use axum::extract::{ConnectInfo, Form, Path, Query, State};
use axum::http::{StatusCode, header};
use axum::response::{Html, IntoResponse, Redirect, Response};
use axum::routing::{get, post};
use serde::Deserialize;
use thumbs_proto::{
    ClientMsg, DEFAULT_SESSION, EventKind, ServerMsg, SessionInfo, SessionState, to_line,
};
use tokio::net::TcpListener;
use tokio::sync::mpsc::{self, UnboundedReceiver, UnboundedSender};

/// Opens one in-process connection to the node.
pub type Connect =
    Arc<dyn Fn() -> (UnboundedSender<ClientMsg>, UnboundedReceiver<ServerMsg>) + Send + Sync>;

/// Renders a page of trace text, run off the async threads since it reads files.
pub type TraceIndex = Arc<dyn Fn() -> anyhow::Result<String> + Send + Sync>;
pub type TracePage = Arc<dyn Fn(&str) -> anyhow::Result<String> + Send + Sync>;

/// Keeps one `capture.put` from the teaching extension, answering with a
/// line for the extension to show.
pub type CaptureSink = Arc<dyn Fn(serde_json::Value) -> Result<String, String> + Send + Sync>;

/// A site served under `/site/`, for teaching and testing on loopback: it
/// takes the method, the path from `/site` with its query, the headers and
/// the body, and gives back a status, headers and a body.
pub type SiteHandler = Arc<
    dyn Fn(&str, &str, Vec<(String, String)>, String) -> (u16, Vec<(String, String)>, String)
        + Send
        + Sync,
>;

/// Takes a capture name: the lesson for it, if thumbs opened one.
pub type LessonFn = Arc<dyn Fn(&str) -> Option<serde_json::Value> + Send + Sync>;
/// Takes a capture name: what thumbs said to Done, or why it couldn't.
pub type DoneFn = Arc<dyn Fn(&str) -> Result<String, String> + Send + Sync>;

/// Showing thumbs a site in the browser: the page Chrome opens on, the
/// lesson the extension takes from it, and the user's Done.
#[derive(Clone)]
pub struct Teach {
    pub page: Arc<dyn Fn(&str) -> String + Send + Sync>,
    pub lesson: LessonFn,
    pub done: DoneFn,
}

pub struct WebOptions {
    pub listen: SocketAddr,
    pub connect: Connect,
    pub trace_index: Option<TraceIndex>,
    pub trace_page: Option<TracePage>,
    pub capture: Option<CaptureSink>,
    pub site: Option<SiteHandler>,
    pub teach: Option<Teach>,
}

/// Binds `opts.listen` and serves until the process ends.
pub async fn serve(opts: WebOptions) -> anyhow::Result<()> {
    let listener = TcpListener::bind(opts.listen).await?;
    serve_on(listener, opts).await
}

/// Serves on a listener the caller already bound, such as one on port 0.
pub async fn serve_on(listener: TcpListener, opts: WebOptions) -> anyhow::Result<()> {
    let app = router(opts).into_make_service_with_connect_info::<SocketAddr>();
    axum::serve(listener, app).await?;
    Ok(())
}

/// The WebSocket alone, on the node's Unix socket, which is how clients on
/// this machine reach it.  No pages: a browser can't open a Unix socket.
pub async fn serve_unix(
    listener: tokio::net::UnixListener,
    connect: Connect,
) -> anyhow::Result<()> {
    let app = Router::new()
        .route(
            "/ws",
            get(
                |State(connect): State<Connect>, upgrade: WebSocketUpgrade| async move {
                    upgrade.on_upgrade(move |socket| bridge(socket, connect))
                },
            ),
        )
        .with_state(connect);
    axum::serve(listener, app).await?;
    Ok(())
}

#[derive(Clone)]
struct App {
    connect: Connect,
    trace_index: Option<TraceIndex>,
    trace_page: Option<TracePage>,
    capture: Option<CaptureSink>,
    site: Option<SiteHandler>,
    teach: Option<Teach>,
}

fn router(opts: WebOptions) -> Router {
    let app = App {
        connect: opts.connect,
        trace_index: opts.trace_index,
        trace_page: opts.trace_page,
        capture: opts.capture,
        site: opts.site,
        teach: opts.teach,
    };
    Router::new()
        .route("/ws", get(ws))
        .route("/", get(chat))
        .route("/stream", get(stream))
        .route("/status", get(status))
        .route("/compose", get(compose))
        .route("/say", post(say))
        .route("/cancel", post(cancel))
        .route("/confirm", post(confirm))
        .route("/sessions", get(sessions))
        .route("/traces", get(traces))
        .route("/trace/{session}", get(trace))
        .route("/capture", post(capture))
        .route("/teach", get(teach_page))
        .route("/teach/lesson", post(teach_lesson))
        .route("/teach/done", post(teach_done))
        .route("/site/{*rest}", axum::routing::any(site))
        .with_state(app)
}

const CLIENT: &str = "web";

/// How long a one-shot request waits for the node's welcome.
const WELCOME_WAIT: Duration = Duration::from_secs(2);

/// Live documents write this often so a closed tab is noticed and its
/// connection to the node dropped.
const HEARTBEAT: Duration = Duration::from_secs(15);

#[derive(Deserialize)]
struct SessionQuery {
    session: Option<String>,
}

impl SessionQuery {
    fn id(self) -> String {
        self.session
            .filter(|s| !s.is_empty())
            .unwrap_or_else(|| DEFAULT_SESSION.to_string())
    }
}

/// `capture.put` from the teaching extension: only over loopback and only
/// from an extension's origin, which a web page can't claim, so a site open
/// in another tab can't feed the builder.
async fn capture(
    State(app): State<App>,
    ConnectInfo(peer): ConnectInfo<SocketAddr>,
    headers: axum::http::HeaderMap,
    body: String,
) -> Response {
    let origin = headers
        .get(header::ORIGIN)
        .and_then(|v| v.to_str().ok())
        .unwrap_or("");
    if !peer.ip().is_loopback() || !origin.starts_with("chrome-extension://") {
        return (
            StatusCode::FORBIDDEN,
            "captures come only from the extension, over loopback\n",
        )
            .into_response();
    }
    let Some(sink) = app.capture else {
        return (StatusCode::NOT_FOUND, "this node takes no captures\n").into_response();
    };
    let msg: serde_json::Value = match serde_json::from_str(&body) {
        Ok(v) => v,
        Err(e) => {
            return (StatusCode::BAD_REQUEST, format!("bad capture.put: {e}\n")).into_response();
        }
    };
    if msg["type"] != "capture.put" {
        return (
            StatusCode::BAD_REQUEST,
            "expected {\"type\": \"capture.put\", ...}\n",
        )
            .into_response();
    }
    match tokio::task::spawn_blocking(move || sink(msg)).await {
        Ok(Ok(line)) => (StatusCode::OK, line).into_response(),
        Ok(Err(e)) => (StatusCode::BAD_REQUEST, e).into_response(),
        Err(e) => (StatusCode::INTERNAL_SERVER_ERROR, e.to_string()).into_response(),
    }
}

/// From the extension, over loopback: the only caller a lesson trusts.
fn from_extension(peer: &SocketAddr, headers: &axum::http::HeaderMap) -> bool {
    let origin = headers
        .get(header::ORIGIN)
        .and_then(|v| v.to_str().ok())
        .unwrap_or("");
    peer.ip().is_loopback() && origin.starts_with("chrome-extension://")
}

#[derive(Deserialize)]
struct TeachQuery {
    #[serde(default)]
    c: String,
}

/// The page Chrome opens on, which the extension takes over.  It holds no
/// secret, so any loopback browser may load it.
async fn teach_page(
    State(app): State<App>,
    ConnectInfo(peer): ConnectInfo<SocketAddr>,
    Query(q): Query<TeachQuery>,
) -> Response {
    let Some(t) = app.teach.filter(|_| peer.ip().is_loopback()) else {
        return (StatusCode::NOT_FOUND, "no lessons here\n").into_response();
    };
    Html((t.page)(&q.c)).into_response()
}

/// The lesson, for the extension: a POST, so Chrome sends its origin.
async fn teach_lesson(
    State(app): State<App>,
    ConnectInfo(peer): ConnectInfo<SocketAddr>,
    headers: axum::http::HeaderMap,
    body: String,
) -> Response {
    if !from_extension(&peer, &headers) {
        return (StatusCode::FORBIDDEN, "lessons go only to the extension\n").into_response();
    }
    let msg: serde_json::Value = serde_json::from_str(&body).unwrap_or_default();
    let capture = msg["capture"].as_str().unwrap_or("");
    match app.teach.and_then(|t| (t.lesson)(capture)) {
        Some(l) => axum::Json(l).into_response(),
        None => (StatusCode::NOT_FOUND, format!("no lesson {capture}\n")).into_response(),
    }
}

async fn teach_done(
    State(app): State<App>,
    ConnectInfo(peer): ConnectInfo<SocketAddr>,
    headers: axum::http::HeaderMap,
    body: String,
) -> Response {
    if !from_extension(&peer, &headers) {
        return (StatusCode::FORBIDDEN, "only the extension says done\n").into_response();
    }
    let Some(t) = app.teach else {
        return (StatusCode::NOT_FOUND, "no lessons here\n").into_response();
    };
    let msg: serde_json::Value = serde_json::from_str(&body).unwrap_or_default();
    let capture = msg["capture"].as_str().unwrap_or("");
    match (t.done)(capture) {
        Ok(line) => (StatusCode::OK, line).into_response(),
        Err(e) => (StatusCode::NOT_FOUND, e).into_response(),
    }
}

async fn site(State(app): State<App>, req: axum::extract::Request) -> Response {
    let Some(handler) = app.site else {
        return (
            StatusCode::NOT_FOUND,
            "no test site; start the node with --test-site\n",
        )
            .into_response();
    };
    let method = req.method().to_string();
    let uri = req.uri();
    let path = uri.path().strip_prefix("/site").unwrap_or("/").to_string();
    let path = match uri.query() {
        Some(q) => format!("{path}?{q}"),
        None => path,
    };
    let headers = req
        .headers()
        .iter()
        .map(|(k, v)| {
            (
                k.to_string(),
                String::from_utf8_lossy(v.as_bytes()).into_owned(),
            )
        })
        .collect();
    let body = match axum::body::to_bytes(req.into_body(), 1 << 20).await {
        Ok(b) => String::from_utf8_lossy(&b).into_owned(),
        Err(_) => return (StatusCode::PAYLOAD_TOO_LARGE, "").into_response(),
    };
    let (status, headers, body) = handler(&method, &path, headers, body);
    let mut resp = Response::new(Body::from(body));
    *resp.status_mut() = StatusCode::from_u16(status).unwrap_or(StatusCode::INTERNAL_SERVER_ERROR);
    for (k, v) in headers {
        if let (Ok(k), Ok(v)) = (
            header::HeaderName::try_from(k),
            header::HeaderValue::try_from(v),
        ) {
            resp.headers_mut().append(k, v);
        }
    }
    resp
}

/// A browser says which page opened a socket and lets any page open one to
/// this machine, where it could drive the agent.  No page of ours does.
async fn ws(
    State(app): State<App>,
    headers: axum::http::HeaderMap,
    upgrade: WebSocketUpgrade,
) -> Response {
    if headers.contains_key(header::ORIGIN) {
        return (StatusCode::FORBIDDEN, "not from a web page").into_response();
    }
    upgrade.on_upgrade(move |socket| bridge(socket, app.connect))
}

/// One node connection per socket, one JSON message per text frame.
async fn bridge(mut socket: WebSocket, connect: Connect) {
    let (tx, mut rx) = connect();
    loop {
        tokio::select! {
            incoming = socket.recv() => match incoming {
                Some(Ok(Message::Text(text))) => match serde_json::from_str::<ClientMsg>(&text) {
                    Ok(msg) => {
                        if tx.send(msg).is_err() {
                            break;
                        }
                    }
                    Err(e) => {
                        let err = ServerMsg::Error { message: format!("bad message: {e}") };
                        if socket.send(Message::Text(to_line(&err).into())).await.is_err() {
                            break;
                        }
                    }
                },
                Some(Ok(Message::Close(_))) | Some(Err(_)) | None => break,
                Some(Ok(_)) => {}
            },
            outgoing = rx.recv() => match outgoing {
                Some(msg) => {
                    if socket.send(Message::Text(to_line(&msg).into())).await.is_err() {
                        break;
                    }
                }
                None => {
                    let _ = socket.send(Message::Close(None)).await;
                    break;
                }
            },
        }
    }
}

async fn chat(Query(q): Query<SessionQuery>) -> Html<String> {
    Html(render::chat_page(&q.id()))
}

/// The composer follows the session's state, so it can offer to steer.
async fn compose(State(app): State<App>, Query(q): Query<SessionQuery>) -> Response {
    let session = q.id();
    live(move |out| async move {
        if out.send(render::compose_head(&session)).await.is_err() {
            return;
        }
        let (tx, rx) = (app.connect)();
        let _ = tx.send(ClientMsg::Hello {
            client: CLIENT.into(),
            filter: Some(turn_kinds()),
        });
        let _ = tx.send(ClientMsg::Attach {
            session: session.clone(),
            from: 0,
        });
        let mut tracker = StateTracker::new(&session);
        pump(out.clone(), rx, |msg| {
            tracker
                .take(msg)
                .then(|| render::compose_update(tracker.state == Some(SessionState::Working)))
        })
        .await;
        drop(tx);
    })
}

fn turn_kinds() -> Vec<String> {
    ["session.opened", "turn.started", "turn.ended"]
        .map(String::from)
        .to_vec()
}

/// Follows one session's model and state from the welcome, its replay and
/// live turn events, and says when something worth redrawing changed.
struct StateTracker {
    session: String,
    model: String,
    endpoint: String,
    state: Option<SessionState>,
    caught_up: bool,
}

impl StateTracker {
    fn new(session: &str) -> StateTracker {
        StateTracker {
            session: session.to_string(),
            model: String::new(),
            endpoint: String::new(),
            state: None,
            caught_up: false,
        }
    }

    /// Applies `msg`, and returns whether the page should redraw: only once
    /// the replay is caught up, so a long history doesn't flicker past.
    fn take(&mut self, msg: ServerMsg) -> bool {
        match msg {
            ServerMsg::Welcome { sessions, .. } => {
                if let Some(info) = sessions.into_iter().find(|s| s.id == self.session) {
                    self.model = info.model;
                    self.state = Some(info.state);
                }
            }
            ServerMsg::Event(e) if e.session == self.session => match e.kind {
                EventKind::SessionOpened { model, config, .. } => {
                    self.model = model;
                    self.endpoint = render::endpoint(&config);
                    self.state.get_or_insert(SessionState::Idle);
                }
                EventKind::TurnStarted {} => self.state = Some(SessionState::Working),
                EventKind::TurnEnded { .. } => self.state = Some(SessionState::Idle),
                _ => return false,
            },
            ServerMsg::Live { session, .. } if session == self.session => {
                self.caught_up = true;
                self.state.get_or_insert(SessionState::Idle);
            }
            ServerMsg::Error { .. } if !self.caught_up => self.caught_up = true,
            _ => return false,
        }
        self.caught_up
    }
}

/// A response that never finishes on its own: `feed` writes HTML chunks to
/// the sender until the node hangs up or the browser goes away.
fn live<F, Fut>(feed: F) -> Response
where
    F: FnOnce(mpsc::Sender<String>) -> Fut,
    Fut: Future<Output = ()> + Send + 'static,
{
    let (tx, rx) = mpsc::channel::<String>(64);
    tokio::spawn(feed(tx));
    let body = futures_util::stream::unfold(rx, |mut rx| async move {
        rx.recv()
            .await
            .map(|chunk| (Ok::<_, Infallible>(chunk), rx))
    });
    (
        [
            (header::CONTENT_TYPE, "text/html; charset=utf-8"),
            (header::CACHE_CONTROL, "no-store"),
            (header::X_CONTENT_TYPE_OPTIONS, "nosniff"),
        ],
        Body::from_stream(body),
    )
        .into_response()
}

/// Pumps node messages into a live document, writing what `step` makes of
/// each, and a blank line on a heartbeat so a closed tab ends the loop.
/// Returns why the node side ended, or `None` when the browser left.
async fn pump(
    out: mpsc::Sender<String>,
    mut rx: UnboundedReceiver<ServerMsg>,
    mut step: impl FnMut(ServerMsg) -> Option<String>,
) -> Option<String> {
    let mut beat = tokio::time::interval(HEARTBEAT);
    beat.tick().await;
    loop {
        let chunk = tokio::select! {
            msg = rx.recv() => match msg {
                Some(msg) => match step(msg) {
                    Some(html) => html,
                    None => continue,
                },
                None => return Some("The node closed the connection.".into()),
            },
            _ = beat.tick() => "\n".into(),
            _ = out.closed() => return None,
        };
        if out.send(chunk).await.is_err() {
            return None;
        }
    }
}

async fn stream(State(app): State<App>, Query(q): Query<SessionQuery>) -> Response {
    let session = q.id();
    live(move |out| async move {
        let (tx, rx) = (app.connect)();
        let _ = tx.send(ClientMsg::Hello {
            client: CLIENT.into(),
            filter: None,
        });
        let _ = tx.send(ClientMsg::Attach {
            session: session.clone(),
            from: 0,
        });
        if out.send(render::stream_head()).await.is_err() {
            return;
        }
        let mut transcript = render::Transcript::new(clock::local_offset());
        transcript.session = session.clone();
        let why = pump(out.clone(), rx, |msg| match msg {
            ServerMsg::Event(e) if e.session == session => {
                Some(transcript.event(&e)).filter(|h| !h.is_empty())
            }
            ServerMsg::Error { message } => Some(render::error_fragment(&message)),
            _ => None,
        })
        .await;
        if let Some(why) = why {
            let _ = out.send(render::stream_tail(&why)).await;
        }
        drop(tx);
    })
}

/// The header's live session line: idle or working, the model and where it runs.
async fn status(State(app): State<App>, Query(q): Query<SessionQuery>) -> Response {
    let session = q.id();
    live(move |out| async move {
        let (tx, rx) = (app.connect)();
        let _ = tx.send(ClientMsg::Hello {
            client: CLIENT.into(),
            filter: Some(turn_kinds()),
        });
        let _ = tx.send(ClientMsg::Attach {
            session: session.clone(),
            from: 0,
        });
        if out.send(render::status_head(&session)).await.is_err() {
            return;
        }
        let mut t = StateTracker::new(&session);
        pump(out.clone(), rx, |msg| {
            t.take(msg)
                .then(|| render::status_update(&t.model, &t.endpoint, t.state))
        })
        .await;
        drop(tx);
    })
}

/// A short-lived connection for one request: hello, then the welcome's
/// session list, or nothing if the node doesn't answer in time.
async fn welcome(app: &App) -> (UnboundedSender<ClientMsg>, Option<Vec<SessionInfo>>) {
    let (tx, mut rx) = (app.connect)();
    let _ = tx.send(ClientMsg::Hello {
        client: CLIENT.into(),
        filter: None,
    });
    let wait = async {
        while let Some(msg) = rx.recv().await {
            if let ServerMsg::Welcome { sessions, .. } = msg {
                return Some(sessions);
            }
        }
        None
    };
    let sessions = tokio::time::timeout(WELCOME_WAIT, wait)
        .await
        .ok()
        .flatten();
    (tx, sessions)
}

#[derive(Deserialize)]
struct SayForm {
    session: Option<String>,
    #[serde(default)]
    text: String,
    urgent: Option<String>,
}

/// A message while the session works is a steer, so it lands in the inbox
/// and the urgent box can cut the model off.
async fn say(State(app): State<App>, Form(form): Form<SayForm>) -> Response {
    let session = SessionQuery {
        session: form.session,
    }
    .id();
    let text = form.text.trim().to_string();
    if !text.is_empty() {
        let (tx, sessions) = welcome(&app).await;
        let working = sessions
            .unwrap_or_default()
            .iter()
            .any(|s| s.id == session && s.state == SessionState::Working);
        let msg = if form.urgent.is_some() || working {
            ClientMsg::Steer {
                session: session.clone(),
                text,
                urgent: form.urgent.is_some(),
            }
        } else {
            ClientMsg::Say {
                session: session.clone(),
                text,
            }
        };
        let _ = tx.send(msg);
    }
    back_to_composer(&session)
}

async fn cancel(State(app): State<App>, Form(form): Form<SayForm>) -> Response {
    let session = SessionQuery {
        session: form.session,
    }
    .id();
    let (tx, _) = (app.connect)();
    let _ = tx.send(ClientMsg::Hello {
        client: CLIENT.into(),
        filter: None,
    });
    let _ = tx.send(ClientMsg::Cancel {
        session: session.clone(),
    });
    back_to_composer(&session)
}

#[derive(Deserialize)]
struct ConfirmForm {
    session: Option<String>,
    ask: String,
    allow: String,
}

/// Allows or refuses a write a script is waiting to make.
async fn confirm(State(app): State<App>, Form(form): Form<ConfirmForm>) -> Response {
    let session = SessionQuery {
        session: form.session,
    }
    .id();
    let (tx, _) = (app.connect)();
    let _ = tx.send(ClientMsg::Hello {
        client: CLIENT.into(),
        filter: None,
    });
    let _ = tx.send(ClientMsg::Confirm {
        ask: form.ask,
        allow: form.allow == "yes",
    });
    back_to_composer(&session)
}

fn back_to_composer(session: &str) -> Response {
    Redirect::to(&format!("/compose?session={}", render::url(session))).into_response()
}

async fn sessions(State(app): State<App>) -> Response {
    match welcome(&app).await.1 {
        Some(list) => Html(render::sessions_page(&list, app.trace_page.is_some())).into_response(),
        None => unavailable("The node didn't answer."),
    }
}

async fn traces(State(app): State<App>) -> Response {
    let Some(index) = app.trace_index else {
        return not_found("This node doesn't serve traces.");
    };
    trace_text("Traces", move || index()).await
}

async fn trace(State(app): State<App>, Path(session): Path<String>) -> Response {
    let Some(page) = app.trace_page else {
        return not_found("This node doesn't serve traces.");
    };
    let title = format!("Trace {session}");
    trace_text(&title, move || page(&session)).await
}

async fn trace_text(
    title: &str,
    f: impl FnOnce() -> anyhow::Result<String> + Send + 'static,
) -> Response {
    match tokio::task::spawn_blocking(f).await {
        Ok(Ok(text)) => Html(render::text_page(title, &text)).into_response(),
        Ok(Err(e)) => not_found(&format!("{e:#}")),
        Err(e) => unavailable(&e.to_string()),
    }
}

fn not_found(why: &str) -> Response {
    (
        StatusCode::NOT_FOUND,
        Html(render::message_page("Not found", why)),
    )
        .into_response()
}

fn unavailable(why: &str) -> Response {
    (
        StatusCode::SERVICE_UNAVAILABLE,
        Html(render::message_page("Unavailable", why)),
    )
        .into_response()
}
