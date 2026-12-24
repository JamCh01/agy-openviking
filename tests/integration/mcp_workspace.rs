//! The workspace that the host names in its answer to `roots/list`, on a server that keeps MCP
//! sessions, as `OpenViking` did before 0.4.14.

use super::*;

/// One request to `/mcp`.
#[derive(Debug, Clone, PartialEq)]
struct Seen {
    method: String,
    peer: Option<String>,
    session: Option<String>,
}

#[derive(Default)]
struct Upstream {
    /// The only key it accepts; empty for any.
    key: Mutex<String>,
    refuse_sessions: AtomicBool,
    /// `DELETE` fails, and the session goes on.
    keep_sessions: AtomicBool,
    /// Requests for a session that is gone are answered once this many have arrived.
    expired_together: AtomicUsize,
    expired: AtomicUsize,
    live: Mutex<Vec<String>>,
    seen: Mutex<Vec<Seen>>,
}

impl Upstream {
    async fn start(self: &Arc<Self>) -> SpawnedServer {
        let router = Router::new()
            .route("/mcp", post(Self::post))
            .route(
                "/mcp",
                axum::routing::delete(
                    |State(up): State<Arc<Self>>, headers: HeaderMap| async move {
                        let gone = headers["mcp-session-id"].to_str().unwrap();
                        up.close(gone)
                    },
                ),
            )
            .with_state(Arc::clone(self));
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        SpawnedServer {
            addr,
            _handle: tokio::spawn(async move {
                let _ = axum::serve(listener, router).await;
            }),
        }
    }

    async fn post(
        State(up): State<Arc<Self>>,
        headers: HeaderMap,
        Json(body): Json<Value>,
    ) -> Response {
        let header = |name| Some(headers.get(name)?.to_str().unwrap().to_string());
        let method = body["method"].as_str().unwrap().to_string();
        let session = header("mcp-session-id");
        up.seen.lock().unwrap().push(Seen {
            method: method.clone(),
            peer: header("x-openviking-actor-peer"),
            session: session.clone(),
        });
        let key = up.key.lock().unwrap().clone();
        if !key.is_empty() && header("authorization") != Some(format!("Bearer {key}")) {
            return StatusCode::UNAUTHORIZED.into_response();
        }
        let id = body["id"].clone();
        if method == "initialize" {
            if up.refuse_sessions.load(Ordering::SeqCst) {
                return StatusCode::SERVICE_UNAVAILABLE.into_response();
            }
            let sid = format!("s-{}", up.count("initialize"));
            up.live.lock().unwrap().push(sid.clone());
            let result = json!({"protocolVersion":"2025-03-26","capabilities":{}});
            return (
                [("mcp-session-id", sid)],
                Json(json!({"jsonrpc":"2.0","id":id,"result":result})),
            )
                .into_response();
        }
        let live = session
            .as_ref()
            .is_some_and(|sid| up.live.lock().unwrap().contains(sid));
        if !live {
            up.expired.fetch_add(1, Ordering::SeqCst);
            while up.expired.load(Ordering::SeqCst) < up.expired_together.load(Ordering::SeqCst) {
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
            return StatusCode::NOT_FOUND.into_response();
        }
        if id.is_null() {
            return StatusCode::ACCEPTED.into_response();
        }
        Json(json!({"jsonrpc":"2.0","id":id,"result":{"session":session}})).into_response()
    }

    fn close(&self, session: &str) -> StatusCode {
        if self.keep_sessions.load(Ordering::SeqCst) {
            return StatusCode::INTERNAL_SERVER_ERROR;
        }
        self.live.lock().unwrap().retain(|sid| sid != session);
        StatusCode::NO_CONTENT
    }

    fn count(&self, method: &str) -> usize {
        let seen = self.seen.lock().unwrap();
        seen.iter().filter(|r| r.method == method).count()
    }

    /// The project and the session of the last tool call that arrived.
    fn last_call(&self) -> (Option<String>, Option<String>) {
        let seen = self.seen.lock().unwrap();
        let call = seen.iter().rfind(|r| r.method == "tools/call").unwrap();
        (call.peer.clone(), call.session.clone())
    }
}

fn some(peer: &str, session: &str) -> (Option<String>, Option<String>) {
    (Some(peer.to_string()), Some(session.to_string()))
}

/// `mcp-proxy` behind a host that supports roots, past the MCP handshake.
struct Proxy {
    child: std::process::Child,
    input: std::process::ChildStdin,
    output: std::io::Lines<BufReader<std::process::ChildStdout>>,
    home: TempDir,
    paths: TestConfigPaths,
}

impl Proxy {
    fn start(server: &SpawnedServer) -> Self {
        let home = TempDir::new().unwrap();
        let paths = setup_test_ovcli(home.path(), &format!("http://{}", server.addr), "test-key");
        let mut child = Command::new(ov_agy_bin())
            .arg("mcp-proxy")
            .current_dir(home.path())
            .env_clear()
            .env("HOME", home.path())
            .env("PLUGIN_ROOT", home.path())
            .env("OPENVIKING_CLI_CONFIG_FILE", &paths.cli_conf)
            // The proxy names the peer only for actor-scoped recall.
            .env("OPENVIKING_RECALL_PEER_SCOPE", "actor")
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .spawn()
            .unwrap();
        let mut proxy = Self {
            input: child.stdin.take().unwrap(),
            output: BufReader::new(child.stdout.take().unwrap()).lines(),
            child,
            home,
            paths,
        };
        proxy.send(&json!({"jsonrpc":"2.0","id":0,"method":"initialize","params":{"capabilities":{"roots":{"listChanged":true}}}}));
        assert_eq!(proxy.read()["id"], 0);
        proxy.send(&json!({"jsonrpc":"2.0","method":"notifications/initialized"}));
        proxy
    }

    fn send(&mut self, frame: &Value) {
        writeln!(self.input, "{frame}").unwrap();
    }

    fn read(&mut self) -> Value {
        let line = self.output.next().expect("the proxy ended").unwrap();
        serde_json::from_str(&line).unwrap()
    }

    fn call(&mut self, id: u64) {
        self.send(&json!({"jsonrpc":"2.0","id":id,"method":"tools/call","params":{"name":"read"}}));
    }

    /// Calls a tool and returns its answer.
    fn call_and_read(&mut self, id: u64) -> Value {
        self.call(id);
        let reply = self.read();
        assert_eq!(reply["id"], id, "{reply}");
        reply
    }

    /// Calls a tool; the proxy first asks for the workspace. Returns the id of that question.
    fn call_and_get_asked(&mut self, id: u64) -> Value {
        self.call(id);
        let asked = self.read();
        assert_eq!(asked["method"], "roots/list", "{asked}");
        asked["id"].clone()
    }

    /// Names a workspace whose configuration gives it `peer`.
    fn answer(&mut self, question: &Value, peer: &str) {
        let dir = self.home.path().join(peer);
        fs::create_dir_all(dir.join(".openviking")).unwrap();
        fs::write(
            dir.join(".openviking/config.json"),
            json!({"peer":{"id":peer}}).to_string(),
        )
        .unwrap();
        let uri = url::Url::from_directory_path(&dir).unwrap();
        self.send(
            &json!({"jsonrpc":"2.0","id":question,"result":{"roots":[{"uri":uri.as_str()}]}}),
        );
    }

    /// What `ov config switch` does to the credential file.
    fn switch_key(&self, server: &SpawnedServer, key: &str) {
        let conf = json!({"url": format!("http://{}", server.addr), "api_key": key});
        fs::write(&self.paths.cli_conf, conf.to_string()).unwrap();
    }

    /// Past the first question, with the project `one` in session `s-2`.
    fn settle(&mut self, up: &Upstream) {
        let question = self.call_and_get_asked(1);
        self.answer(&question, "one");
        assert_eq!(self.read()["id"], 1);
        assert_eq!(up.last_call(), some("one", "s-2"));
    }

    fn finish(mut self) {
        drop(self.input);
        assert!(self.child.wait().unwrap().success());
    }
}

/// A request waits only so long for the host to name its workspace. The answer still counts when
/// it arrives after that, once, unless the proxy has asked again since.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_workspace_named_late_still_applies() {
    let up = Arc::new(Upstream::default());
    let mut proxy = Proxy::start(&up.start().await);

    let first = proxy.call_and_get_asked(1);
    assert_eq!(proxy.read()["id"], 1, "the call does not wait forever");
    assert_eq!(up.last_call(), (None, Some("s-1".to_string())));

    proxy.answer(&first, "late");
    proxy.call_and_read(2);
    assert_eq!(up.last_call(), some("late", "s-2"));
    proxy.answer(&first, "repeated");
    proxy.call_and_read(3);
    assert_eq!(up.last_call(), some("late", "s-2"));

    proxy.send(&json!({"jsonrpc":"2.0","method":"notifications/roots/list_changed"}));
    let second = proxy.call_and_get_asked(4);
    proxy.answer(&first, "outdated");
    proxy.answer(&second, "current");
    assert_eq!(proxy.read()["id"], 4);
    assert_eq!(up.last_call(), some("current", "s-3"));
    proxy.answer(&second, "repeated");
    proxy.call_and_read(5);
    assert_eq!(up.last_call(), some("current", "s-3"));
    proxy.finish();
}

/// Neither silence nor an error tells which folders are open now, so the workspace stays. An
/// empty list does: there is none.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn only_an_answer_changes_the_workspace() {
    let up = Arc::new(Upstream::default());
    let mut proxy = Proxy::start(&up.start().await);
    proxy.settle(&up);
    let changed = json!({"jsonrpc":"2.0","method":"notifications/roots/list_changed"});

    proxy.send(&changed);
    let unanswered = proxy.call_and_get_asked(2);
    assert_eq!(proxy.read()["id"], 2, "the call does not wait forever");
    assert_eq!(up.last_call(), some("one", "s-2"));

    let failed = |question: &Value| {
        let error = json!({"code": -32603, "message": "try again"});
        json!({"jsonrpc":"2.0","id":question,"error":error})
    };
    proxy.send(&failed(&unanswered));
    proxy.call_and_read(3);
    assert_eq!(up.last_call(), some("one", "s-2"));
    proxy.send(&changed);
    let question = proxy.call_and_get_asked(4);
    proxy.send(&failed(&question));
    assert_eq!(proxy.read()["id"], 4);
    assert_eq!(up.last_call(), some("one", "s-2"));

    proxy.send(&changed);
    let question = proxy.call_and_get_asked(5);
    proxy.send(&json!({"jsonrpc":"2.0","id":question,"result":{"roots":[]}}));
    assert_eq!(proxy.read()["id"], 5);
    assert_eq!(up.last_call(), (None, Some("s-3".to_string())));
    proxy.finish();
}

/// A changed workspace leaves the session of the old one for good, also when the server goes on
/// with it and refuses a new one. That costs the request, not the proxy.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_failed_reconnect_costs_one_request() {
    let up = Arc::new(Upstream::default());
    let mut proxy = Proxy::start(&up.start().await);
    proxy.settle(&up);

    up.keep_sessions.store(true, Ordering::SeqCst);
    up.refuse_sessions.store(true, Ordering::SeqCst);
    proxy.send(&json!({"jsonrpc":"2.0","method":"notifications/roots/list_changed"}));
    let question = proxy.call_and_get_asked(2);
    proxy.answer(&question, "two");
    let refused = proxy.read();
    assert_eq!(refused["id"], 2);
    assert!(refused["error"].is_object(), "{refused}");
    assert_eq!(up.count("initialize"), 3, "it tried to open a session");
    assert_eq!(up.count("tools/call"), 1, "nothing went out without one");

    up.refuse_sessions.store(false, Ordering::SeqCst);
    assert_eq!(proxy.call_and_read(3)["result"]["session"], "s-4");
    assert_eq!(up.last_call(), some("two", "s-4"));
    proxy.finish();
}

/// Requests that lose the same session share one attempt to replace it, also when it fails.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_failed_reconnect_is_not_repeated_for_every_waiting_request() {
    let up = Arc::new(Upstream::default());
    let mut proxy = Proxy::start(&up.start().await);
    proxy.settle(&up);

    up.live.lock().unwrap().clear();
    up.expired_together.store(3, Ordering::SeqCst);
    up.refuse_sessions.store(true, Ordering::SeqCst);
    for id in 2..5 {
        proxy.call(id);
    }
    for _ in 2..5 {
        let refused = proxy.read();
        let detail = refused["error"]["data"]["detail"].as_str();
        assert!(detail.unwrap().contains("re-initialization"), "{refused}");
    }
    assert_eq!(up.count("initialize"), 3, "one attempt for all three");
    proxy.finish();
}

/// Switched credentials leave the session of the old ones for good, like a changed workspace.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn switched_credentials_never_use_the_old_session() {
    let up = Arc::new(Upstream::default());
    let server = up.start().await;
    let mut proxy = Proxy::start(&server);
    proxy.settle(&up);

    *up.key.lock().unwrap() = "a-longer-second-key".to_string();
    proxy.switch_key(&server, "a-longer-second-key");
    up.keep_sessions.store(true, Ordering::SeqCst);
    up.refuse_sessions.store(true, Ordering::SeqCst);
    assert!(proxy.call_and_read(2)["error"].is_object());
    up.refuse_sessions.store(false, Ordering::SeqCst);
    assert_eq!(proxy.call_and_read(3)["result"]["session"], "s-4");
    proxy.finish();
}

/// While no session is open, the only answer that can show rejected credentials is the one to
/// `initialize`.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_lost_session_opens_again_with_switched_credentials() {
    let up = Arc::new(Upstream::default());
    let server = up.start().await;
    let mut proxy = Proxy::start(&server);
    proxy.settle(&up);

    *up.key.lock().unwrap() = "a-longer-second-key".to_string();
    proxy.send(&json!({"jsonrpc":"2.0","method":"notifications/roots/list_changed"}));
    let question = proxy.call_and_get_asked(2);
    proxy.answer(&question, "two");
    assert!(proxy.read()["error"].is_object());

    proxy.switch_key(&server, "a-longer-second-key");
    let reply = proxy.call_and_read(3);
    assert!(reply["result"]["session"].is_string(), "{reply}");
    assert_eq!(up.last_call().0.as_deref(), Some("two"));
    proxy.finish();
}
