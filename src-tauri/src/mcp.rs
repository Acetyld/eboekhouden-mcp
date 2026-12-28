//! The local MCP server: Streamable HTTP on 127.0.0.1, a bearer token per
//! installation, loopback Host only and no browser Origin, so no website can
//! reach it. Tools that read are marked read-only; the ones that change the books go through tools.rs's `write_tool`.

use std::sync::{Arc, RwLock};

use axum::{
    Router,
    extract::{Request, State},
    http::{HeaderMap, StatusCode, header},
    middleware::{self, Next},
    response::{IntoResponse, Response},
};
use rmcp::transport::streamable_http_server::{
    StreamableHttpServerConfig, StreamableHttpService, session::local::LocalSessionManager,
};

use crate::state::AppState;
use crate::tools::EbMcp;

mod idle;

pub const PORT: u16 = 47821;
pub const PATH: &str = "/mcp";

/// How long an MCP session may sit unused before the app forgets it.
const SESSION_IDLE: std::time::Duration = std::time::Duration::from_secs(24 * 60 * 60);
/// The same for `eb-mcp-server`: a gateway opens sessions all day and need not close them.
pub const SERVER_SESSION_IDLE: std::time::Duration = std::time::Duration::from_secs(60 * 60);

pub fn url() -> String {
    format!("http://127.0.0.1:{PORT}{PATH}")
}

/// The HTTP app: the MCP service behind the token check.
pub fn router(state: Arc<AppState>, token: Arc<RwLock<String>>) -> Router {
    router_for(
        state,
        token,
        &["127.0.0.1".to_owned(), "localhost".to_owned()],
        None,
    )
}

/// The HTTP app for requests that name one of `hosts` in their Host header (without the port). The app takes
/// loopback only; `eb-mcp-server` also the name the gateway reaches it by on their own network. With `forget_after`
/// a session that nobody used for that long is forgotten (idle.rs), which takes a tokio runtime.
pub fn router_for(
    state: Arc<AppState>,
    token: Arc<RwLock<String>>,
    hosts: &[String],
    forget_after: Option<std::time::Duration>,
) -> Router {
    let mut config = StreamableHttpServerConfig::default()
        .with_allowed_hosts(hosts.iter().cloned())
        // An empty allow list plus enforcement: any request with an Origin header is refused.
        .enforce_origin_validation();
    config.json_response = true;
    // rmcp forgets a session nobody used for five minutes and answers 404 on its id after that. An AI client
    // pauses longer than that all the time (the user reads, approves, has lunch), and its first call after
    // the pause then failed. A session costs next to nothing here and ends with the app, so it may sit unused
    // for a day; a client that outlasts even that starts a new one (the bridge does so by itself).
    // With `forget_after` idle.rs ends the sessions, and rmcp's own limit, which also ends one that is in use, is off.
    let mut sessions = LocalSessionManager::default();
    sessions.session_config.keep_alive = forget_after.is_none().then_some(SESSION_IDLE);
    let sessions = Arc::new(sessions);
    let service = StreamableHttpService::new(
        move || Ok(EbMcp::new(state.clone())),
        sessions.clone(),
        config,
    );
    let mut router = Router::new().nest_service(PATH, service);
    if let Some(after) = forget_after {
        let usage = Arc::default();
        idle::forget(&usage, sessions, after);
        router = router.layer(middleware::from_fn_with_state(usage, idle::count));
    }
    router.layer(middleware::from_fn_with_state(token, require_token))
}

async fn require_token(
    State(token): State<Arc<RwLock<String>>>,
    request: Request,
    next: Next,
) -> Response {
    let ok = bearer_matches(request.headers(), &token.read().unwrap());
    if ok {
        next.run(request).await
    } else {
        (
            StatusCode::UNAUTHORIZED,
            [(header::WWW_AUTHENTICATE, "Bearer")],
            "Token ontbreekt of klopt niet",
        )
            .into_response()
    }
}

fn bearer_matches(headers: &HeaderMap, token: &str) -> bool {
    let Some(value) = headers
        .get(header::AUTHORIZATION)
        .and_then(|v| v.to_str().ok())
    else {
        return false;
    };
    let Some(given) = value.strip_prefix("Bearer ") else {
        return false;
    };
    constant_time_eq(given.trim().as_bytes(), token.as_bytes())
}

fn constant_time_eq(a: &[u8], b: &[u8]) -> bool {
    if a.len() != b.len() {
        return false;
    }
    a.iter().zip(b).fold(0u8, |acc, (x, y)| acc | (x ^ y)) == 0
}

/// Binds 127.0.0.1:PORT and serves until the app quits.
pub async fn serve(state: Arc<AppState>, token: Arc<RwLock<String>>) -> std::io::Result<()> {
    let listener = tokio::net::TcpListener::bind(("127.0.0.1", PORT)).await?;
    axum::serve(listener, router(state, token)).await
}

/// Binds `address` and serves `router` until the process ends (`eb-mcp-server`).
pub async fn serve_at(address: std::net::SocketAddr, router: Router) -> std::io::Result<()> {
    let listener = tokio::net::TcpListener::bind(address).await?;
    axum::serve(listener, router).await
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::body::Body;
    use http_body_util::BodyExt;
    use tower::ServiceExt;

    const TOKEN: &str = "0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef";

    fn app() -> Router {
        let state =
            crate::state::testing::state_with(Default::default(), "http://127.0.0.1:9/v1/api/");
        router(Arc::new(state), Arc::new(RwLock::new(TOKEN.to_owned())))
    }

    fn initialize(auth: Option<&str>, host: &str, origin: Option<&str>) -> Request<Body> {
        let body = serde_json::json!({
            "jsonrpc": "2.0", "id": 1, "method": "initialize",
            "params": {"protocolVersion": "2025-06-18", "capabilities": {}, "clientInfo": {"name": "test", "version": "1"}}
        });
        let mut builder = Request::builder()
            .method("POST")
            .uri(PATH)
            .header(header::HOST, host)
            .header(header::CONTENT_TYPE, "application/json")
            .header(header::ACCEPT, "application/json, text/event-stream");
        if let Some(auth) = auth {
            builder = builder.header(header::AUTHORIZATION, auth);
        }
        if let Some(origin) = origin {
            builder = builder.header(header::ORIGIN, origin);
        }
        builder.body(Body::from(body.to_string())).unwrap()
    }

    #[tokio::test]
    async fn answers_with_the_right_token() {
        let response = app()
            .oneshot(initialize(
                Some(&format!("Bearer {TOKEN}")),
                "127.0.0.1:47821",
                None,
            ))
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::OK);
        let body = response.into_body().collect().await.unwrap().to_bytes();
        let text = String::from_utf8_lossy(&body);
        assert!(text.contains("\"title\":\"e-Boekhouden MCP\""), "{text}");
    }

    #[tokio::test]
    async fn refuses_without_or_with_a_wrong_token() {
        let none = app()
            .oneshot(initialize(None, "127.0.0.1:47821", None))
            .await
            .unwrap();
        assert_eq!(none.status(), StatusCode::UNAUTHORIZED);
        let wrong = app()
            .oneshot(initialize(Some("Bearer nope"), "127.0.0.1:47821", None))
            .await
            .unwrap();
        assert_eq!(wrong.status(), StatusCode::UNAUTHORIZED);
        let basic = app()
            .oneshot(initialize(
                Some(&format!("Basic {TOKEN}")),
                "127.0.0.1:47821",
                None,
            ))
            .await
            .unwrap();
        assert_eq!(basic.status(), StatusCode::UNAUTHORIZED);
    }

    #[tokio::test]
    async fn refuses_any_browser_origin() {
        let auth = format!("Bearer {TOKEN}");
        for origin in ["https://evil.example", "http://127.0.0.1:47821", "null"] {
            let response = app()
                .oneshot(initialize(Some(&auth), "127.0.0.1:47821", Some(origin)))
                .await
                .unwrap();
            assert!(
                response.status().is_client_error(),
                "{origin}: {}",
                response.status()
            );
        }
    }

    #[tokio::test]
    async fn refuses_a_foreign_host() {
        let auth = format!("Bearer {TOKEN}");
        let response = app()
            .oneshot(initialize(Some(&auth), "evil.example:47821", None))
            .await
            .unwrap();
        assert!(response.status().is_client_error(), "{}", response.status());
    }

    /// Initialize, list the tools and call `status` over real HTTP, the way a client does.
    #[tokio::test]
    async fn serves_the_read_only_tools_end_to_end() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        tokio::spawn(async move { axum::serve(listener, app()).await.unwrap() });
        let http = reqwest::Client::new();
        let url = format!("http://127.0.0.1:{port}{PATH}");
        let post = |body: serde_json::Value, session: Option<String>| {
            let mut request = http
                .post(&url)
                .bearer_auth(TOKEN)
                .header("accept", "application/json, text/event-stream")
                .header("mcp-protocol-version", "2025-06-18")
                .json(&body);
            if let Some(s) = session {
                request = request.header("mcp-session-id", s);
            }
            request.send()
        };
        let init = post(
            serde_json::json!({"jsonrpc": "2.0", "id": 1, "method": "initialize", "params": {"protocolVersion": "2025-06-18", "capabilities": {}, "clientInfo": {"name": "test", "version": "1"}}}),
            None,
        )
        .await
        .unwrap();
        assert_eq!(init.status(), 200);
        let session = init
            .headers()
            .get("mcp-session-id")
            .map(|v| v.to_str().unwrap().to_owned());
        post(
            serde_json::json!({"jsonrpc": "2.0", "method": "notifications/initialized"}),
            session.clone(),
        )
        .await
        .unwrap();

        // Answers come as JSON or, in session mode, as server-sent events: take the JSON-RPC message either way.
        let message = |body: String| -> serde_json::Value {
            if let Ok(value) = serde_json::from_str(&body) {
                return value;
            }
            body.lines()
                .filter_map(|l| l.strip_prefix("data:"))
                .filter_map(|d| serde_json::from_str::<serde_json::Value>(d.trim()).ok())
                .find(|v| v.get("id").is_some())
                .unwrap_or_else(|| panic!("no JSON-RPC answer in {body}"))
        };
        let list = message(
            post(
                serde_json::json!({"jsonrpc": "2.0", "id": 2, "method": "tools/list"}),
                session.clone(),
            )
            .await
            .unwrap()
            .text()
            .await
            .unwrap(),
        );
        let tools = list["result"]["tools"].as_array().unwrap();
        let names: Vec<&str> = tools.iter().map(|t| t["name"].as_str().unwrap()).collect();
        for want in [
            "status",
            "relaties",
            "relatie",
            "mutaties",
            "open_posten",
            "bankregels",
            "grootboek",
            "balans",
            "winst_en_verlies",
            "btw",
            "uren",
            "digitaal_archief",
            "mutatie_bijlagen",
            "bijlage_downloaden",
            "bijlage_bekijken",
            "get",
            "mutatie",
            "mutaties_met_regels",
            "facturen",
            "factuur",
            "abonnementen",
            "abonnement",
            "factuur_pdf",
            "emailsjablonen",
            "offertes",
            "offerte",
            "offerte_pdf",
            "sjablonen",
            "sjabloon",
            "kvk_zoeken",
            "kvk_adres",
            "akkoord_status",
            "akkoord_intrekken",
            "inloggen",
        ] {
            assert!(names.contains(&want), "{want} missing from {names:?}");
        }
        // The parts that live in their own module name their tools themselves (tools/*.rs).
        let [part_reads, part_writes, part_destructive] = crate::tools::part_tools();
        for want in part_reads.iter().chain(&part_writes) {
            assert!(names.contains(want), "{want} missing from {names:?}");
        }
        for name in &part_destructive {
            assert!(
                part_writes.contains(name),
                "{name} cannot be undone but is not listed as a write"
            );
        }
        // The tools that change the books say so; the three that cannot be undone say that too.
        let writes = [
            // Changes nothing in the books, but takes a proposal out of EB MCP's queue: not a read.
            "akkoord_intrekken",
            // Changes nothing in the books either, but opens a session with e-Boekhouden.
            "inloggen",
            "mutatie_toevoegen",
            "mutatie_wijzigen",
            "archief_uploaden",
            "archief_koppelen",
            "factuur_toevoegen",
            "factuur_wijzigen",
            "factuur_verwijderen",
            "factuur_crediteren",
            "factuur_verwerken",
            "abonnement_toevoegen",
            "abonnement_wijzigen",
            "abonnement_verwijderen",
            "abonnementen_factureren",
            "mutatie_verwijderen",
            "archief_verwijderen",
            "factuur_mailen",
            "emailsjabloon_toevoegen",
            "emailsjabloon_wijzigen",
            "emailsjabloon_verwijderen",
            "offerte_toevoegen",
            "offerte_wijzigen",
            "offerte_verwijderen",
            "sjabloon_toevoegen",
            "sjabloon_wijzigen",
            "sjabloon_verwijderen",
            "relatie_toevoegen",
            "relatie_wijzigen",
            "relatie_verwijderen",
        ];
        let destructive = [
            "relatie_verwijderen",
            "offerte_verwijderen",
            "sjabloon_verwijderen",
            "mutatie_verwijderen",
            "archief_verwijderen",
            "factuur_mailen",
            "emailsjabloon_verwijderen",
            "factuur_verwijderen",
            "factuur_crediteren",
            "abonnement_verwijderen",
            "abonnementen_factureren",
        ];
        for tool in tools {
            let name = tool["name"].as_str().unwrap();
            let writes_it = writes.contains(&name) || part_writes.contains(&name);
            assert_eq!(tool["annotations"]["readOnlyHint"], !writes_it, "{name}");
            if writes_it {
                assert_eq!(
                    tool["annotations"]["destructiveHint"],
                    destructive.contains(&name) || part_destructive.contains(&name),
                    "{name}"
                );
            }
        }
        assert_eq!(
            names.len(),
            32 + writes.len() + part_reads.len() + part_writes.len()
        );
        assert_eq!(crate::tools::tool_count(), names.len());

        let call = message(
            post(serde_json::json!({"jsonrpc": "2.0", "id": 3, "method": "tools/call", "params": {"name": "status", "arguments": {}}}), session.clone())
                .await
                .unwrap()
                .text()
                .await
                .unwrap(),
        );
        let text = call["result"]["content"][0]["text"].as_str().unwrap();
        assert!(text.contains("\"alleen_lezen\":true"), "{text}");

        // A tool without any account explains how to add one, and goes nowhere near e-Boekhouden.
        let call = message(
            post(serde_json::json!({"jsonrpc": "2.0", "id": 4, "method": "tools/call", "params": {"name": "relaties", "arguments": {"zoek": "bakker"}}}), session)
                .await
                .unwrap()
                .text()
                .await
                .unwrap(),
        );
        assert_eq!(call["result"]["isError"], true);
        assert!(
            call["result"]["content"][0]["text"]
                .as_str()
                .unwrap()
                .contains("nog geen account")
        );
    }

    /// A stand-in for e-Boekhouden's API with the three calls a new mutatie needs, keeping what it was sent.
    async fn eboekhouden(seen: Arc<std::sync::Mutex<Vec<serde_json::Value>>>) -> String {
        eboekhouden_after(seen, std::time::Duration::ZERO).await
    }

    /// The same, but it books only after `wait`.
    async fn eboekhouden_after(
        seen: Arc<std::sync::Mutex<Vec<serde_json::Value>>>,
        wait: std::time::Duration,
    ) -> String {
        use axum::routing::{get, post};
        let app = axum::Router::new()
            .route(
                "/v1/api/grootboekrekening/gridtable",
                get(|| async {
                    axum::Json(serde_json::json!({
                        "colMetadata": [{"name": "id"}, {"name": "code"}, {"name": "omschrijving"}, {"name": "categorie"}, {"name": "inactief"}],
                        "data": [[11, "1010", "Bank", "Betalingsmiddelen", false], [45, "4550", "Bankkosten", "Winst en Verlies", false]]
                    }))
                }),
            )
            .route(
                "/v1/api/btwinfo/all",
                get(|| async { axum::Json(serde_json::json!([{"code": "GEEN", "omschrijving": "Geen btw", "percentage": 0, "soort": ""}])) }),
            )
            .route(
                // The unprocessed bank lines: the one the tests book, in the shape the real grid has.
                "/v1/api/import/gridtable",
                get(|| async {
                    axum::Json(serde_json::json!({
                        "colMetadata": [{"name": "id"}, {"name": "datum"}, {"name": "rekening"}, {"name": "mutDatum"}, {"name": "mutBedrag"}, {"name": "mutOmschrijving"}, {"name": "mutFactuur"}, {"name": "grootboekId"}, {"name": "opmerking"}, {"name": "hasFiles"}, {"name": "verwerkFailureReason"}],
                        "data": [[465233844u64, "2026-11-10T08:00:00", "NL00BANK0123456789", "2026-11-06T00:00:00", -2.0, "BCK*Parkeergarage Dams Groningen", "", 11, null, null, null]],
                        "rowCount": 1, "offset": 0, "limit": 2000
                    }))
                }),
            )
            .route(
                "/v1/api/mutatie",
                post(move |axum::Json(body): axum::Json<serde_json::Value>| {
                    let seen = seen.clone();
                    async move {
                        tokio::time::sleep(wait).await;
                        seen.lock().unwrap().push(body);
                        axum::Json(serde_json::json!({"mutNr": 3908, "mutId": 4770877556u64}))
                    }
                }),
            );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        format!("http://127.0.0.1:{port}/v1/api/")
    }

    #[tokio::test]
    async fn a_change_waits_for_the_user_and_goes_out_only_when_approved() {
        use crate::accounts::{AccountInput, Rights, Store};
        let seen = Arc::new(std::sync::Mutex::new(Vec::new()));
        let jar = Arc::new(crate::state::testing::FakeJar::default());
        let state = Arc::new(crate::state::testing::state_with(
            jar.clone(),
            &eboekhouden(seen.clone()).await,
        ));
        let account = state
            .accounts
            .add(AccountInput {
                label: "Studio Noord".into(),
                username: "lisa@studionoord.example".into(),
                store: Store::System,
                op_ref: None,
                op_title: None,
                op_vault: None,
                rights: Rights::OFF,
            })
            .unwrap();
        state.jar_put("sessie", vec![("auth-token".into(), "jwt".into())]);
        state.add_session(account.id, &account.label, "sessie");
        let set_write = |mode: Rights| {
            state
                .accounts
                .update(
                    account.id,
                    AccountInput {
                        label: "Studio Noord".into(),
                        username: "lisa@studionoord.example".into(),
                        store: Store::System,
                        op_ref: None,
                        op_title: None,
                        op_vault: None,
                        rights: mode,
                    },
                )
                .unwrap();
        };

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let mcp = router(state.clone(), Arc::new(RwLock::new(TOKEN.to_owned())));
        tokio::spawn(async move { axum::serve(listener, mcp).await.unwrap() });
        let http = reqwest::Client::new();
        let url = format!("http://127.0.0.1:{port}{PATH}");
        let post = |body: serde_json::Value, session: Option<String>| {
            let mut request = http
                .post(&url)
                .bearer_auth(TOKEN)
                .header("accept", "application/json, text/event-stream")
                .header("mcp-protocol-version", "2025-06-18")
                .json(&body);
            if let Some(s) = session {
                request = request.header("mcp-session-id", s);
            }
            request.send()
        };
        let init = post(
            serde_json::json!({"jsonrpc": "2.0", "id": 1, "method": "initialize", "params": {"protocolVersion": "2025-06-18", "capabilities": {}, "clientInfo": {"name": "test", "title": "Claude", "version": "1"}}}),
            None,
        )
        .await
        .unwrap();
        let session = init
            .headers()
            .get("mcp-session-id")
            .map(|v| v.to_str().unwrap().to_owned());
        post(
            serde_json::json!({"jsonrpc": "2.0", "method": "notifications/initialized"}),
            session.clone(),
        )
        .await
        .unwrap();
        let book = |id: u32| {
            let call = post(
                serde_json::json!({"jsonrpc": "2.0", "id": id, "method": "tools/call", "params": {"name": "mutatie_toevoegen", "arguments": {
                    "soort": "geld_uitgegeven", "datum": "2026-11-06", "rekening": "1010", "omschrijving": "Parkeergarage",
                    "regels": [{"tegenrekening": "4550", "bedrag": 2}], "bankregel_id": 465233844u64
                }}}),
                session.clone(),
            );
            async move {
                let body = call.await.unwrap().text().await.unwrap();
                let answer = serde_json::from_str::<serde_json::Value>(&body)
                    .ok()
                    .unwrap_or_else(|| {
                        body.lines()
                            .filter_map(|l| l.strip_prefix("data:"))
                            .filter_map(|d| {
                                serde_json::from_str::<serde_json::Value>(d.trim()).ok()
                            })
                            .find(|v| v.get("id").is_some())
                            .unwrap_or_else(|| panic!("no JSON-RPC answer in {body}"))
                    });
                (
                    answer["result"]["isError"] == true,
                    answer["result"]["content"][0]["text"]
                        .as_str()
                        .unwrap_or_default()
                        .to_owned(),
                )
            }
        };
        let ask_status = |id: u64| {
            let call = post(
                serde_json::json!({"jsonrpc": "2.0", "id": 90, "method": "tools/call", "params": {"name": "akkoord_status", "arguments": {"voorstel_id": id}}}),
                session.clone(),
            );
            async move { answer_of(call.await.unwrap().text().await.unwrap()) }
        };
        // The one proposal that is up, checked against what the tool asked for.
        let proposal_up = || {
            let list = state.approvals.list();
            assert_eq!(list.len(), 1, "{list:?}");
            let proposal = list.into_iter().next().unwrap();
            assert_eq!(proposal.title, "Mutatie toevoegen: Geld uitgegeven");
            assert_eq!(proposal.client, "Claude");
            assert!(!proposal.danger);
            assert!(
                proposal
                    .lines
                    .iter()
                    .any(|l| l.label == "Regel 1" && l.value == "4550 Bankkosten: 2,00 (Geen btw)"),
                "{:?}",
                proposal.lines
            );
            // The bank line was read from e-Boekhouden and is shown as the statement has it; it matches the booking.
            assert!(
                proposal.lines.iter().any(|l| l.label == "Bankregel"
                    && l.value == "06-11-2026, -2,00: BCK*Parkeergarage Dams Groningen (id 465233844); deze boeking verwerkt hem"),
                "{:?}",
                proposal.lines
            );
            assert!(
                !proposal.lines.iter().any(|l| l.label == "Let op"),
                "{:?}",
                proposal.lines
            );
            proposal
        };
        let request = serde_json::json!({
            "mutatie": {"rekening": 11, "datum": "2026-11-06", "soort": 6, "inEx": "IN", "omschrijving": "Parkeergarage"},
            "mutatieRegels": [{"index": 0, "tegenRekening": 45, "btwCode": "GEEN", "bedrag": 2.0}],
            "importId": 465233844u64
        });

        // Writing is off: refused, and nothing was even read from e-Boekhouden.
        let (is_error, text) = book(2).await;
        assert!(is_error && text.contains("alleen-lezen"), "{text}");
        assert_eq!(state.approvals.count(), 0);
        assert!(
            state.approvals.history(None).is_empty(),
            "nothing was asked"
        );

        // With approval the call answers at once that the change waits; the user says no: nothing goes out.
        set_write(Rights::ASK);
        // A bank line that is not among the unprocessed ones (a wrong id, or one that was processed already) is
        // refused before the user is asked anything: booking it would put the same money in the books twice.
        let unknown = post(
            serde_json::json!({"jsonrpc": "2.0", "id": 30, "method": "tools/call", "params": {"name": "mutatie_toevoegen", "arguments": {
                // The account code as a number, as a client sent it (2026-11-12): read as the text 1010, so the
                // call gets as far as the bank line instead of being refused for its kind.
                "soort": "geld_uitgegeven", "datum": "2026-11-06", "rekening": 1010, "omschrijving": "Parkeergarage",
                "regels": [{"tegenrekening": 4550, "bedrag": "2"}], "bankregel_id": 1
            }}}),
            session.clone(),
        )
        .await
        .unwrap()
        .text()
        .await
        .unwrap();
        let (is_error, text) = answer_of(unknown);
        assert!(
            is_error && text.contains("Bankregel 1 staat niet bij de onverwerkte bankregels"),
            "{text}"
        );
        assert_eq!(state.approvals.count(), 0);
        assert!(
            state.approvals.history(None).is_empty(),
            "nothing was asked"
        );
        assert!(seen.lock().unwrap().is_empty(), "nothing was sent");

        // The AI client takes its own waiting request back: it leaves the queue, nothing goes out, the history
        // says who and why, and the tool that asked ends as not carried out.
        let withdraw = |call: u32, id: u64| {
            let sent = post(
                serde_json::json!({"jsonrpc": "2.0", "id": call, "method": "tools/call", "params": {"name": "akkoord_intrekken", "arguments": {
                    "voorstel_id": id, "reden": "  Verkeerde\n tegenrekening.  "
                }}}),
                session.clone(),
            );
            async move { answer_of(sent.await.unwrap().text().await.unwrap()) }
        };
        let (is_error, text) = book(31).await;
        assert!(!is_error, "{text}");
        let taken_back = waiting_id(&text);
        assert_eq!(proposal_up().id, taken_back);
        let (is_error, text) = withdraw(32, taken_back).await;
        assert!(
            !is_error && text.contains("\"status\":\"ingetrokken\""),
            "{text}"
        );
        assert_eq!(state.approvals.count(), 0);
        let record = settled(&state, taken_back).await;
        assert_eq!(record.status, crate::approvals::Status::Withdrawn);
        assert_eq!(
            record.error.as_deref(),
            Some("Ingetrokken door Claude: Verkeerde tegenrekening. Er is niets gewijzigd.")
        );
        assert!(seen.lock().unwrap().is_empty(), "nothing was sent");
        assert_eq!(
            mcp_entry(&state, taken_back).outcome,
            crate::reqlog::Outcome::Refused
        );
        let (_, status) = ask_status(taken_back).await;
        assert!(
            status.contains("\"status\":\"ingetrokken\"")
                && status.contains("\"besluit\":\"ingetrokken\""),
            "{status}"
        );
        // Not a second time, and not a proposal that does not exist.
        let (is_error, text) = withdraw(33, taken_back).await;
        assert!(
            is_error && text.contains("wacht niet meer op akkoord (status: ingetrokken)"),
            "{text}"
        );
        let (is_error, text) = withdraw(34, 999_999).await;
        assert!(
            is_error && text.contains("Er is geen voorstel met id 999999"),
            "{text}"
        );

        let (is_error, text) = book(3).await;
        assert!(!is_error, "waiting is not an error: {text}");
        let id = waiting_id(&text);
        assert!(text.contains("akkoord_status"), "{text}");
        assert_eq!(proposal_up().id, id);
        assert_eq!(state.log.running(), 0, "a waiting change holds up no quit");
        let entry = mcp_entry(&state, id);
        assert_eq!(entry.outcome, crate::reqlog::Outcome::Waiting);
        assert!(state.approvals.decide(id, false, 1));
        let record = settled(&state, id).await;
        assert_eq!(record.status, crate::approvals::Status::Refused);
        assert!(seen.lock().unwrap().is_empty());
        let refused = mcp_entry(&state, id);
        assert_eq!(refused.outcome, crate::reqlog::Outcome::Refused);
        // The wait ran until the refusal; nothing ran after it.
        let (started, ended) = (
            refused.wait_started_at.unwrap(),
            refused.wait_ended_at.unwrap(),
        );
        assert_eq!(refused.waited_ms, ended - started);
        assert_eq!(
            refused.duration_ms - refused.waited_ms,
            started - refused.at
        );
        let (_, status) = ask_status(id).await;
        assert!(status.contains("\"status\":\"geweigerd\""), "{status}");

        // The user approves: exactly the request e-Boekhouden's own screen sends, made in the background.
        let (is_error, text) = book(4).await;
        assert!(!is_error, "{text}");
        let id = waiting_id(&text);
        assert_eq!(proposal_up().id, id);
        let (_, status) = ask_status(id).await;
        assert!(status.contains("\"status\":\"wacht\""), "{status}");
        assert!(
            seen.lock().unwrap().is_empty(),
            "nothing goes out before the answer"
        );
        assert!(state.approvals.decide(id, true, 2));
        let record = settled(&state, id).await;
        assert_eq!(record.status, crate::approvals::Status::Done, "{record:?}");
        assert_eq!(*seen.lock().unwrap(), vec![request.clone()]);
        assert_eq!(state.approvals.count(), 0, "an answered proposal is gone");
        let (is_error, status) = ask_status(id).await;
        assert!(!is_error, "{status}");
        let status: serde_json::Value = serde_json::from_str(&status).unwrap();
        assert_eq!(status["status"], "uitgevoerd");
        assert_eq!(status["besluit"], "goedgekeurd");
        assert_eq!(status["resultaat"]["data"]["mutNr"], 3908);
        // The log links the e-Boekhouden calls to the MCP call and shows how it ended.
        let entry = mcp_entry(&state, id);
        assert_eq!(entry.outcome, crate::reqlog::Outcome::Ok);
        assert!(entry.result.unwrap().to_string().contains("3908"));
        let posted = entry.calls.iter().any(|call| {
            matches!(state.log.get(*call), Some(crate::reqlog::Entry::Eb(e)) if e.method == "POST" && e.path == "mutatie")
        });
        assert!(posted, "the POST is linked to the MCP call");
        // The reads came before the wait, the POST after the approval.
        let (started, ended) = (entry.wait_started_at.unwrap(), entry.wait_ended_at.unwrap());
        assert_eq!(entry.waited_ms, ended - started);
        for call in &entry.calls {
            let Some(crate::reqlog::Entry::Eb(e)) = state.log.get(*call) else {
                panic!("call {call} is not in the log")
            };
            if e.method == "POST" {
                assert!(
                    e.at >= ended,
                    "{} at {} before the approval {ended}",
                    e.path,
                    e.at
                );
            } else {
                assert!(
                    e.at <= started,
                    "{} at {} after the wait began {started}",
                    e.path,
                    e.at
                );
            }
        }
        let detail = state.approvals.get(id).unwrap();
        assert_eq!(detail.body, request);
        assert_eq!(detail.args["omschrijving"], "Parkeergarage");

        // Without approval the booking goes straight through, and the history says so.
        set_write(Rights::AUTO);
        let (is_error, text) = book(5).await;
        assert!(!is_error, "{text}");
        assert!(text.contains("\"mutNr\":3908"), "{text}");
        assert_eq!(seen.lock().unwrap().len(), 2);
        assert_eq!(state.approvals.count(), 0);
        let auto = &state.approvals.history(Some(1))[0];
        assert_eq!(auto.decision, Some(crate::approvals::Decision::Auto));
        assert_eq!(auto.status, crate::approvals::Status::Done);
        let ran = mcp_entry(&state, auto.proposal.id);
        assert_eq!(
            (ran.wait_started_at, ran.waited_ms),
            (None, 0),
            "it never waited"
        );

        // The levels are per kind of change. An account that only lets AI clients delete refuses a booking, and
        // says which kind is off; status names all four.
        set_write(Rights {
            delete: crate::accounts::Level::Ask,
            ..Rights::OFF
        });
        let (is_error, text) = book(6).await;
        assert!(
            is_error && text.contains("staat boeken en wijzigen niet toe"),
            "{text}"
        );
        assert_eq!(seen.lock().unwrap().len(), 2, "nothing went out");
        let (_, status) = answer_of(
            post(
                serde_json::json!({"jsonrpc": "2.0", "id": 91, "method": "tools/call", "params": {"name": "status", "arguments": {}}}),
                session.clone(),
            )
            .await
            .unwrap()
            .text()
            .await
            .unwrap(),
        );
        assert!(
            status.contains(
                r#""rechten":{"boeken_en_wijzigen":"uit","ingrijpend":"uit","versturen":"uit","verwijderen":"met akkoord"}"#
            ) && status.contains(r#""alleen_lezen":false"#),
            "{status}"
        );
        set_write(Rights::AUTO);

        // Approved after the account signed out: it fails as "Niet ingelogd", and nothing went out.
        set_write(Rights::ASK);
        let (_, text) = book(6).await;
        let id = waiting_id(&text);
        state.sign_out(account.id, "test");
        assert!(state.approvals.decide(id, true, 3));
        let record = settled(&state, id).await;
        assert_eq!(record.status, crate::approvals::Status::Failed);
        assert!(
            record
                .error
                .as_deref()
                .unwrap_or_default()
                .starts_with("Niet ingelogd"),
            "{record:?}"
        );
        assert_eq!(mcp_entry(&state, id).outcome, crate::reqlog::Outcome::Error);
        assert_eq!(seen.lock().unwrap().len(), 2);
        let (_, status) = ask_status(id).await;
        assert!(status.contains("\"status\":\"mislukt\""), "{status}");

        // Writing turned off while a change waits: it is refused, and can no longer be approved.
        state.add_session(account.id, &account.label, "sessie");
        let (_, text) = book(7).await;
        let id = waiting_id(&text);
        set_write(Rights::OFF);
        assert_eq!(
            state.approvals.end_account(
                account.id,
                crate::approvals::Answer::Refused(crate::approvals::REFUSED_READ_ONLY.into()),
                4
            ),
            1
        );
        assert!(!state.approvals.decide(id, true, 5));
        assert_eq!(
            settled(&state, id).await.status,
            crate::approvals::Status::Refused
        );
        assert_eq!(seen.lock().unwrap().len(), 2);

        // Without an id: the proposals of the last day, newest first.
        let (is_error, list) = message_text(
            post(
                serde_json::json!({"jsonrpc": "2.0", "id": 91, "method": "tools/call", "params": {"name": "akkoord_status", "arguments": {}}}),
                session.clone(),
            )
            .await
            .unwrap()
            .text()
            .await
            .unwrap(),
        );
        assert!(!is_error, "{list}");
        let list: serde_json::Value = serde_json::from_str(&list).unwrap();
        let states: Vec<&str> = list["voorstellen"]
            .as_array()
            .unwrap()
            .iter()
            .map(|p| p["status"].as_str().unwrap())
            .collect();
        assert_eq!(
            states,
            [
                "geweigerd",
                "mislukt",
                "uitgevoerd",
                "uitgevoerd",
                "geweigerd",
                "ingetrokken",
            ]
        );
    }

    /// On the server a session nobody uses is forgotten: its id gets the 404 on which a client starts a new one,
    /// and what was signed in or waited for approval is still there. A session with a call that still runs (also
    /// when its client went away), with a stream that is still open or with one call after the other is in use,
    /// however long that takes.
    #[tokio::test]
    async fn the_server_forgets_only_sessions_nobody_uses() {
        use crate::accounts::{AccountInput, Rights, Store};
        use std::time::Duration;
        const IDLE: Duration = Duration::from_secs(1);
        const LONGER: Duration = Duration::from_millis(2500);
        let seen = Arc::new(std::sync::Mutex::new(Vec::new()));
        let state = Arc::new(crate::state::testing::state_with(
            Arc::new(crate::state::testing::FakeJar::default()),
            &eboekhouden_after(seen.clone(), LONGER).await,
        ));
        state.set_headless();
        state.set_chat_approval(true);
        let account = state
            .accounts
            .add(AccountInput {
                label: "Studio Noord".into(),
                username: "lisa@studionoord.example".into(),
                store: Store::System,
                op_ref: None,
                op_title: None,
                op_vault: None,
                rights: Rights::ASK,
            })
            .unwrap();
        state.jar_put("sessie", vec![("auth-token".into(), "jwt".into())]);
        state.add_session(account.id, &account.label, "sessie");
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}{PATH}", listener.local_addr().unwrap());
        let mcp = router_for(
            state.clone(),
            Arc::new(RwLock::new(TOKEN.to_owned())),
            &["127.0.0.1".to_owned()],
            Some(IDLE),
        );
        tokio::spawn(async move { axum::serve(listener, mcp).await.unwrap() });

        let http = reqwest::Client::new();
        let request = |method: reqwest::Method, session: Option<&str>| {
            let request = http
                .request(method, &url)
                .bearer_auth(TOKEN)
                .header("accept", "application/json, text/event-stream")
                .header("mcp-protocol-version", "2025-06-18");
            match session {
                Some(id) => request.header("mcp-session-id", id),
                None => request,
            }
        };
        let post = |body: serde_json::Value, session: Option<&str>| {
            request(reqwest::Method::POST, session).json(&body).send()
        };
        let open = async || {
            let init = post(
                serde_json::json!({"jsonrpc": "2.0", "id": 1, "method": "initialize", "params": {"protocolVersion": "2025-06-18", "capabilities": {}, "clientInfo": {"name": "test", "version": "1"}}}),
                None,
            )
            .await
            .unwrap();
            let id = init.headers()["mcp-session-id"]
                .to_str()
                .unwrap()
                .to_owned();
            init.text().await.unwrap();
            let ready =
                serde_json::json!({"jsonrpc": "2.0", "method": "notifications/initialized"});
            post(ready, Some(&id)).await.unwrap();
            id
        };
        let call = async |session: &str, name: &str, arguments: serde_json::Value| {
            let sent = post(
                serde_json::json!({"jsonrpc": "2.0", "id": 2, "method": "tools/call", "params": {"name": name, "arguments": arguments}}),
                Some(session),
            )
            .await
            .unwrap();
            assert_eq!(sent.status(), 200, "{name}");
            answer_of(sent.text().await.unwrap())
        };
        let list = async |session: &str| {
            let list = serde_json::json!({"jsonrpc": "2.0", "id": 3, "method": "tools/list"});
            post(list, Some(session)).await.unwrap().status()
        };

        // A booking that waits for approval, and the call that gives it.
        let booking = serde_json::json!({
            "soort": "geld_uitgegeven", "datum": "2026-11-06", "rekening": "1010", "omschrijving": "Parkeergarage",
            "regels": [{"tegenrekening": "4550", "bedrag": 2}], "bankregel_id": 465233844u64
        });
        let propose = async |session: &str| {
            let (is_error, text) = call(session, "mutatie_toevoegen", booking.clone()).await;
            assert!(!is_error, "{text}");
            let waiting: serde_json::Value = serde_json::from_str(&text).unwrap();
            serde_json::json!({"voorstel_id": waiting_id(&text), "administratie": waiting["account"], "wijziging": waiting["titel"], "details": waiting["details"]})
        };

        // A call that books, by a client that goes away during it.
        let walk_away = async |session: &str, name: &str, arguments: serde_json::Value| {
            let gone = request(reqwest::Method::POST, Some(session))
                .json(&serde_json::json!({"jsonrpc": "2.0", "id": 4, "method": "tools/call", "params": {"name": name, "arguments": arguments}}))
                .timeout(IDLE / 5)
                .send()
                .await;
            let cut_off = match gone {
                Ok(answer) => answer.text().await.is_err(),
                Err(e) => e.is_timeout(),
            };
            assert!(cut_off, "{name}: the client goes away during the call");
            tokio::time::sleep(IDLE * 8 / 5).await;
            assert_eq!(list(session).await, 200, "{name}: the call still runs");
            tokio::time::sleep(LONGER + IDLE).await;
            assert_eq!(list(session).await, 404, "{name}: the call is done");
        };

        let all = futures_util::future::join5(
            async {
                let session = open().await;
                let yes = propose(&session).await;
                tokio::time::sleep(LONGER).await;
                assert_eq!(list(&session).await, 404);

                // Another session approves it: neither the proposal nor the sign-in went with the first one. The
                // booking takes longer than a session may sit unused, and the session is still there after it.
                let session = open().await;
                let (is_error, text) = call(&session, "akkoord_geven", yes).await;
                assert!(!is_error && text.contains("\"uitgevoerd\""), "{text}");
                assert_eq!(list(&session).await, 200, "after a long call");
            },
            async {
                let session = open().await;
                let yes = propose(&session).await;
                walk_away(&session, "akkoord_geven", yes).await;
            },
            async {
                // This one hands its context on before it books.
                let session = open().await;
                let change =
                    serde_json::json!({"actie": "mutatie_toevoegen", "gegevens": booking.clone()});
                walk_away(&session, "uitvoeren", change).await;
            },
            async {
                let session = open().await;
                let stream = request(reqwest::Method::GET, Some(&session))
                    .send()
                    .await
                    .unwrap();
                assert_eq!(stream.status(), 200);
                tokio::time::sleep(LONGER).await;
                assert_eq!(list(&session).await, 200, "a stream is open");
                drop(stream);
                tokio::time::sleep(LONGER).await;
                assert_eq!(list(&session).await, 404, "the stream was closed");
            },
            async {
                let session = open().await;
                for _ in 0..25 {
                    assert_eq!(list(&session).await, 200, "one after the other");
                    tokio::time::sleep(IDLE / 10).await;
                }
            },
        );
        // Forgetting must not get in the way of what goes on, so nothing here may hang.
        tokio::time::timeout(Duration::from_secs(60), all)
            .await
            .expect("the server answers");
        assert_eq!(seen.lock().unwrap().len(), 3, "each booking went out once");
    }

    /// `inloggen` starts the sign-in the app's own button starts, waits for its end and tells how it went.
    /// `eb-mcp-server`: no window to approve in. A change waits with its lines for the AI client to show, goes
    /// out only through `akkoord_geven` with the user's words, and the history says it was approved in the chat.
    #[tokio::test]
    async fn a_change_is_approved_in_the_chat_on_the_server() {
        use crate::accounts::{AccountInput, Rights, Store};
        let seen = Arc::new(std::sync::Mutex::new(Vec::new()));
        let jar = Arc::new(crate::state::testing::FakeJar::default());
        let state = Arc::new(crate::state::testing::state_with(
            jar.clone(),
            &eboekhouden(seen.clone()).await,
        ));
        state.set_headless();
        state.set_chat_approval(true);
        let account = state
            .accounts
            .add(AccountInput {
                label: "Studio Noord".into(),
                username: "lisa@studionoord.example".into(),
                store: Store::System,
                op_ref: None,
                op_title: None,
                op_vault: None,
                rights: Rights::ASK,
            })
            .unwrap();
        state.jar_put("sessie", vec![("auth-token".into(), "jwt".into())]);
        state.add_session(account.id, &account.label, "sessie");

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let mcp = router_for(
            state.clone(),
            Arc::new(RwLock::new(TOKEN.to_owned())),
            &["eb-mcp".to_owned()],
            Some(SERVER_SESSION_IDLE),
        );
        tokio::spawn(async move { axum::serve(listener, mcp).await.unwrap() });
        let http = reqwest::Client::new();
        let url = format!("http://127.0.0.1:{port}{PATH}");
        let post = |body: serde_json::Value, session: Option<String>, host: &str| {
            let mut request = http
                .post(&url)
                .bearer_auth(TOKEN)
                .header(header::HOST, host)
                .header("accept", "application/json, text/event-stream")
                .header("mcp-protocol-version", "2025-06-18")
                .json(&body);
            if let Some(s) = session {
                request = request.header("mcp-session-id", s);
            }
            request.send()
        };
        let initialize = serde_json::json!({"jsonrpc": "2.0", "id": 1, "method": "initialize", "params": {"protocolVersion": "2025-06-18", "capabilities": {}, "clientInfo": {"name": "test", "title": "Claude", "version": "1"}}});
        // Only the gateway's name for the server is a host it answers to.
        let local = post(initialize.clone(), None, "127.0.0.1").await.unwrap();
        assert!(!local.status().is_success(), "{}", local.status());
        let init = post(initialize, None, "eb-mcp:47821").await.unwrap();
        assert!(init.status().is_success(), "{}", init.status());
        let session = init
            .headers()
            .get("mcp-session-id")
            .map(|v| v.to_str().unwrap().to_owned());
        let instructions = init.text().await.unwrap();
        assert!(
            instructions.contains("AKKOORD GEEFT DE GEBRUIKER IN ZIJN APP"),
            "{instructions}"
        );
        post(
            serde_json::json!({"jsonrpc": "2.0", "method": "notifications/initialized"}),
            session.clone(),
            "eb-mcp",
        )
        .await
        .unwrap();
        let call = |id: u32, name: &str, arguments: serde_json::Value| {
            let sent = post(
                serde_json::json!({"jsonrpc": "2.0", "id": id, "method": "tools/call", "params": {"name": name, "arguments": arguments}}),
                session.clone(),
                "eb-mcp",
            );
            async move { answer_of(sent.await.unwrap().text().await.unwrap()) }
        };
        let tools = post(
            serde_json::json!({"jsonrpc": "2.0", "id": 2, "method": "tools/list"}),
            session.clone(),
            "eb-mcp",
        )
        .await
        .unwrap()
        .text()
        .await
        .unwrap();
        assert!(
            tools.contains("\"akkoord_geven\""),
            "the server offers akkoord_geven"
        );
        assert!(
            tools.contains("\"anthropic/requiresUserInteraction\":true"),
            "akkoord_geven asks the user in the client: {tools}"
        );

        let booking = serde_json::json!({
            "soort": "geld_uitgegeven", "datum": "2026-11-06", "rekening": "1010", "omschrijving": "Parkeergarage",
            "regels": [{"tegenrekening": "4550", "bedrag": 2}], "bankregel_id": 465233844u64
        });
        let (is_error, text) = call(3, "mutatie_toevoegen", booking.clone()).await;
        assert!(!is_error, "{text}");
        let id = waiting_id(&text);
        // What the AI client shows the user, and the one way on.
        assert!(text.contains("4550 Bankkosten: 2,00"), "{text}");
        assert!(text.contains("akkoord_geven"), "{text}");
        assert!(
            seen.lock().unwrap().is_empty(),
            "nothing goes out before the yes"
        );

        // The approval prompt shows titel and details: they must match the proposal, or nothing is approved.
        let waiting: serde_json::Value = serde_json::from_str(&text).unwrap();
        let titel = waiting["titel"].as_str().unwrap().to_owned();
        let adm = waiting["account"].as_str().unwrap().to_owned();
        let details = waiting["details"].as_str().unwrap().to_owned();
        assert!(details.contains("4550 Bankkosten: 2,00"), "{details}");
        let (is_error, text) = call(
            4,
            "akkoord_geven",
            serde_json::json!({"voorstel_id": id, "administratie": adm, "wijziging": titel, "details": "Tegenrekening: 4550 Bankkosten: 200,00"}),
        )
        .await;
        assert!(is_error && text.contains("kloppen niet"), "{text}");
        assert!(seen.lock().unwrap().is_empty());

        // The user's yes: the change runs and the answer is its outcome.
        let (is_error, text) = call(
            5,
            "akkoord_geven",
            serde_json::json!({"voorstel_id": id, "administratie": adm, "wijziging": titel, "details": details}),
        )
        .await;
        assert!(!is_error, "{text}");
        let value: serde_json::Value = serde_json::from_str(&text).unwrap();
        assert_eq!(value["status"], "uitgevoerd", "{text}");
        assert_eq!(value["besluit"], "goedgekeurd");
        assert_eq!(value["resultaat"]["data"]["mutNr"], 3908);
        assert_eq!(
            value["akkoord_in_de_chat"],
            "Goedgekeurd in de app via Claude"
        );
        assert_eq!(seen.lock().unwrap().len(), 1);
        let record = settled(&state, id).await;
        assert_eq!(record.status, crate::approvals::Status::Done);
        assert!(record.approved_in_chat.is_some());

        // Not twice.
        let (is_error, text) = call(
            6,
            "akkoord_geven",
            serde_json::json!({"voorstel_id": id, "administratie": adm, "wijziging": titel, "details": details}),
        )
        .await;
        assert!(
            is_error && text.contains("wacht niet op akkoord (status: uitgevoerd)"),
            "{text}"
        );
        assert_eq!(seen.lock().unwrap().len(), 1);

        // A proposal older than the half hour is taken back instead of approved.
        let booking_again = booking.clone();
        let (_, text) = call(7, "mutatie_toevoegen", booking).await;
        let old = waiting_id(&text);
        state.approvals.age_for_test(old, 31 * 60 * 1000);
        let (is_error, text) = call(
            8,
            "akkoord_geven",
            serde_json::json!({"voorstel_id": old, "administratie": adm, "wijziging": titel, "details": details}),
        )
        .await;
        assert!(is_error && text.contains("ouder dan 30 minuten"), "{text}");
        let record = settled(&state, old).await;
        assert_eq!(record.status, crate::approvals::Status::Withdrawn);
        assert_eq!(seen.lock().unwrap().len(), 1, "nothing more went out");

        // The user's words cannot be checked on a server, so the chat approves adding and changing only: a
        // deletion, something that goes out or a far-reaching change stays where it is.
        let (danger, _answer) = state.approvals.ask(
            crate::approvals::Ask {
                account_id: account.id,
                account: account.label.clone(),
                client: "Claude".into(),
                tool: "mutatie_verwijderen".into(),
                title: "Mutatie 3908 verwijderen".into(),
                lines: Vec::new(),
                danger: true,
                file: None,
                statement: None,
            },
            crate::approvals::Technical {
                args: serde_json::Value::Null,
                body: serde_json::Value::Null,
                log_id: None,
            },
            crate::state::now_ms(),
        );
        let (is_error, text) = call(
            9,
            "akkoord_geven",
            serde_json::json!({"voorstel_id": danger.id, "administratie": account.label, "wijziging": "Mutatie 3908 verwijderen", "details": ""}),
        )
        .await;
        assert!(
            is_error && text.contains("daarvoor geldt akkoord in de chat niet"),
            "{text}"
        );
        assert_eq!(
            state.approvals.get(danger.id).unwrap().record.status,
            crate::approvals::Status::Waiting
        );
        assert_eq!(seen.lock().unwrap().len(), 1, "nothing more went out");
        assert!(state.cannot_approve(true).is_some());
        assert!(state.cannot_approve(false).is_none());
        // Behind a phone approval (the gateway's mcp-gate) the chat may approve those too, when asked for.
        state.set_chat_approval_danger(true);
        assert!(state.cannot_approve(true).is_none());
        state.set_chat_approval_danger(false);

        // uitvoeren: one call, the approval prompt of the client is the yes, the change runs at once.
        let (is_error, text) = call(
            20,
            "uitvoeren",
            serde_json::json!({"actie": "mutatie_toevoegen", "gegevens": booking_again.clone()}),
        )
        .await;
        assert!(!is_error, "{text}");
        let value: serde_json::Value = serde_json::from_str(&text).unwrap();
        assert_eq!(value["status"], "uitgevoerd", "{text}");
        assert_eq!(
            value["akkoord_in_de_chat"],
            "Goedgekeurd in de app via Claude (uitvoeren)"
        );
        assert_eq!(seen.lock().unwrap().len(), 2, "uitvoeren sent it once");
        let (is_error, text) = call(
            21,
            "uitvoeren",
            serde_json::json!({"actie": "bankregels", "gegevens": {}}),
        )
        .await;
        assert!(is_error && text.contains("leest alleen"), "{text}");
        let (is_error, text) = call(
            22,
            "uitvoeren",
            serde_json::json!({"actie": "akkoord_geven", "gegevens": {}}),
        )
        .await;
        assert!(is_error && text.contains("niet via uitvoeren"), "{text}");
        let (is_error, text) = call(
            23,
            "uitvoeren",
            serde_json::json!({"actie": "bestaat_niet", "gegevens": {}}),
        )
        .await;
        assert!(is_error && text.contains("geen tool"), "{text}");
        assert_eq!(seen.lock().unwrap().len(), 2);

        // Akkoord in de chat off: nobody can approve on a server, so a change that asks is refused at once
        // instead of waiting for a yes that cannot come.
        state.set_chat_approval(false);
        let waiting = state.approvals.count();
        let (is_error, text) = call(10, "mutatie_toevoegen", booking_again).await;
        assert!(
            is_error && text.contains("kan niemand akkoord geven"),
            "{text}"
        );
        assert_eq!(state.approvals.count(), waiting, "no proposal was queued");
        assert_eq!(seen.lock().unwrap().len(), 2, "nothing more went out");
    }

    /// A server tells its AI client that nobody can approve there when Akkoord in de chat is off.
    #[test]
    fn a_server_without_chat_approval_says_nobody_can_approve() {
        use rmcp::ServerHandler;
        let state = Arc::new(crate::state::testing::state_with(
            Default::default(),
            "http://127.0.0.1:9/v1/api/",
        ));
        assert_eq!(state.cannot_approve(true), None, "the app has its window");
        state.set_headless();
        assert!(state.cannot_approve(false).is_some());
        let server = crate::tools::EbMcp::new(state.clone());
        assert!(!server.tool_names().iter().any(|t| t == "akkoord_geven"));
        let instructions = server.get_info().instructions.unwrap_or_default();
        assert!(
            instructions.contains("OP DEZE SERVER KAN NIEMAND AKKOORD GEVEN"),
            "{instructions}"
        );
        assert!(!instructions.contains("akkoord_geven"), "{instructions}");
    }

    /// The app has its own window to approve in: no `akkoord_geven` there.
    #[tokio::test]
    async fn the_app_offers_no_approval_in_the_chat() {
        let state = Arc::new(crate::state::testing::state_with(
            Default::default(),
            "http://127.0.0.1:9/v1/api/",
        ));
        let tools = crate::tools::EbMcp::new(state.clone()).tool_names();
        assert!(!tools.iter().any(|t| t == "akkoord_geven"));
        assert!(tools.iter().any(|t| t == "akkoord_intrekken"));
        state.set_chat_approval(true);
        let tools = crate::tools::EbMcp::new(state).tool_names();
        assert!(tools.iter().any(|t| t == "akkoord_geven"));
    }

    #[tokio::test]
    async fn the_inloggen_tool_signs_an_account_in_and_reports_how_it_went() {
        use crate::accounts::{AccountInput, Rights, Store};
        use crate::signin::{SigninEvent, Step};
        let jar = Arc::new(crate::state::testing::FakeJar::default());
        let state = Arc::new(crate::state::testing::state_with(jar, "http://127.0.0.1:9"));
        let account = state
            .accounts
            .add(AccountInput {
                label: "Studio Noord".into(),
                username: "lisa@studionoord.example".into(),
                store: Store::System,
                op_ref: None,
                op_title: None,
                op_vault: None,
                rights: Rights::OFF,
            })
            .unwrap();

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let mcp = router(state.clone(), Arc::new(RwLock::new(TOKEN.to_owned())));
        tokio::spawn(async move { axum::serve(listener, mcp).await.unwrap() });
        let http = reqwest::Client::new();
        let url = format!("http://127.0.0.1:{port}{PATH}");
        let post = |body: serde_json::Value, session: Option<String>| {
            let mut request = http
                .post(&url)
                .bearer_auth(TOKEN)
                .header("accept", "application/json, text/event-stream")
                .header("mcp-protocol-version", "2025-06-18")
                .json(&body);
            if let Some(s) = session {
                request = request.header("mcp-session-id", s);
            }
            request.send()
        };
        let init = post(
            serde_json::json!({"jsonrpc": "2.0", "id": 1, "method": "initialize", "params": {"protocolVersion": "2025-06-18", "capabilities": {}, "clientInfo": {"name": "test", "version": "1"}}}),
            None,
        )
        .await
        .unwrap();
        let session = init
            .headers()
            .get("mcp-session-id")
            .map(|v| v.to_str().unwrap().to_owned());
        post(
            serde_json::json!({"jsonrpc": "2.0", "method": "notifications/initialized"}),
            session.clone(),
        )
        .await
        .unwrap();
        let inloggen = || {
            let request = post(
                serde_json::json!({"jsonrpc": "2.0", "id": 9, "method": "tools/call", "params": {"name": "inloggen", "arguments": {}}}),
                session.clone(),
            );
            async move { answer_of(request.await.unwrap().text().await.unwrap()) }
        };

        // Without the app around it there is nothing to start a sign-in with.
        let (error, text) = inloggen().await;
        assert!(
            error && text.contains("kan nu geen aanmelding starten"),
            "{text}"
        );

        // The app's sign-in, stood in for: it ends the way `outcome` says, and a good one leaves a session.
        let outcome = Arc::new(std::sync::Mutex::new(Step::Failed));
        let started = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let (weak, how, count) = (Arc::downgrade(&state), outcome.clone(), started.clone());
        state.on_sign_in(move |id| {
            count.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            let state = weak.upgrade().unwrap();
            let step = *how.lock().unwrap();
            let message = match step {
                Step::Done => {
                    state.jar_put("sessie", vec![("auth-token".into(), "jwt".into())]);
                    state.add_session(id, "Studio Noord", "sessie");
                    None
                }
                Step::Failed => Some("De gebruikersnaam of het wachtwoord klopt niet".to_owned()),
                _ => None,
            };
            state.signins.end_for_test(SigninEvent {
                account_id: id,
                step,
                message,
            });
        });

        let (error, text) = inloggen().await;
        assert!(error, "{text}");
        assert!(
            text.contains("is mislukt: De gebruikersnaam of het wachtwoord klopt niet"),
            "{text}"
        );
        assert!(text.contains("niet telkens opnieuw"), "{text}");

        *outcome.lock().unwrap() = Step::Cancelled;
        let (error, text) = inloggen().await;
        assert!(error && text.contains("gestopt"), "{text}");

        *outcome.lock().unwrap() = Step::Done;
        let (error, text) = inloggen().await;
        assert!(!error, "{text}");
        let value: serde_json::Value = serde_json::from_str(&text).unwrap();
        assert_eq!(value["status"], "ingelogd");
        assert_eq!(value["account"], "Studio Noord");
        assert_eq!(started.load(std::sync::atomic::Ordering::SeqCst), 3);

        // Signed in already: no second sign-in is started.
        let (error, text) = inloggen().await;
        assert!(!error && text.contains("was al ingelogd"), "{text}");
        assert_eq!(started.load(std::sync::atomic::Ordering::SeqCst), 3);
        assert!(state.sign_out(account.id, "test"));

        // No answer and no secret of the account reaches the client.
        assert!(!text.contains("jwt") && !text.contains("lisa@"), "{text}");
    }

    /// The JSON-RPC answer in a body that is plain JSON or server-sent events: whether it is an error, and its text.
    fn message_text(body: String) -> (bool, String) {
        answer_of(body)
    }

    /// An upload to the digitaal archief puts its file on the proposal, so Akkoord can show it before Goedkeuren.
    #[tokio::test]
    async fn an_upload_shows_its_file_on_the_proposal() {
        use crate::accounts::{AccountInput, Rights, Store};
        let jar = Arc::new(crate::state::testing::FakeJar::default());
        let seen = Arc::new(std::sync::Mutex::new(Vec::new()));
        let state = Arc::new(crate::state::testing::state_with(
            jar.clone(),
            &eboekhouden(seen.clone()).await,
        ));
        let account = state
            .accounts
            .add(AccountInput {
                label: "Studio Noord".into(),
                username: "lisa@studionoord.example".into(),
                store: Store::System,
                op_ref: None,
                op_title: None,
                op_vault: None,
                rights: Rights::ASK,
            })
            .unwrap();
        state.jar_put("sessie", vec![("auth-token".into(), "jwt".into())]);
        state.add_session(account.id, &account.label, "sessie");
        let dir = std::env::temp_dir().join(format!("ebmcp-upload-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        let bon = dir.join("bon.png");
        std::fs::write(&bon, b"\x89PNG bon").unwrap();

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let mcp = router(state.clone(), Arc::new(RwLock::new(TOKEN.to_owned())));
        tokio::spawn(async move { axum::serve(listener, mcp).await.unwrap() });
        let http = reqwest::Client::new();
        let url = format!("http://127.0.0.1:{port}{PATH}");
        let post = |body: serde_json::Value, session: Option<String>| {
            let mut request = http
                .post(&url)
                .bearer_auth(TOKEN)
                .header("accept", "application/json, text/event-stream")
                .header("mcp-protocol-version", "2025-06-18")
                .json(&body);
            if let Some(s) = session {
                request = request.header("mcp-session-id", s);
            }
            request.send()
        };
        let init = post(
            serde_json::json!({"jsonrpc": "2.0", "id": 1, "method": "initialize", "params": {"protocolVersion": "2025-06-18", "capabilities": {}, "clientInfo": {"name": "test", "title": "Claude", "version": "1"}}}),
            None,
        )
        .await
        .unwrap();
        let session = init
            .headers()
            .get("mcp-session-id")
            .map(|v| v.to_str().unwrap().to_owned());
        post(
            serde_json::json!({"jsonrpc": "2.0", "method": "notifications/initialized"}),
            session.clone(),
        )
        .await
        .unwrap();
        let call = post(
            serde_json::json!({"jsonrpc": "2.0", "id": 2, "method": "tools/call", "params": {"name": "archief_uploaden", "arguments": {"pad": bon.to_string_lossy()}}}),
            session.clone(),
        )
        .await
        .unwrap();
        let (_, text) = answer_of(call.text().await.unwrap());
        let id = waiting_id(&text);
        let file = state.approvals.list()[0]
            .file
            .clone()
            .expect("the proposal has its file");
        assert_eq!((file.name.as_str(), file.size), ("bon.png", 8));
        assert_eq!(file.kind.as_deref(), Some("image/png"));
        assert!(file.openable);
        assert_eq!(
            file.sent, None,
            "the bytes are not sent along with the proposal"
        );
        let (waiting, sent) = state.approvals.waiting_file(id).unwrap();
        let preview = waiting.preview(&sent);
        assert!(!preview.changed);
        assert_eq!(&sent[..], b"\x89PNG bon", "the preview is what goes out");
        assert!(seen.lock().unwrap().is_empty(), "nothing went out");
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// With "Wacht op akkoord in de aanroep" on, the call stays open until the user answered and then gives the
    /// outcome itself; a client that asked for progress hears meanwhile that it waits. When the user takes longer
    /// than the setting allows, the call answers that the change waits, and the change still runs after Goedkeuren.
    #[tokio::test]
    async fn a_change_can_wait_in_the_call_for_the_users_answer() {
        use crate::accounts::{AccountInput, Rights, Store};
        let seen = Arc::new(std::sync::Mutex::new(Vec::new()));
        let jar = Arc::new(crate::state::testing::FakeJar::default());
        let state = Arc::new(crate::state::testing::state_with(
            jar.clone(),
            &eboekhouden(seen.clone()).await,
        ));
        let account = state
            .accounts
            .add(AccountInput {
                label: "Studio Noord".into(),
                username: "lisa@studionoord.example".into(),
                store: Store::System,
                op_ref: None,
                op_title: None,
                op_vault: None,
                rights: Rights::ASK,
            })
            .unwrap();
        state.jar_put("sessie", vec![("auth-token".into(), "jwt".into())]);
        state.add_session(account.id, &account.label, "sessie");
        state.set_approval_wait(Some(std::time::Duration::from_secs(30)));

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let mcp = router(state.clone(), Arc::new(RwLock::new(TOKEN.to_owned())));
        tokio::spawn(async move { axum::serve(listener, mcp).await.unwrap() });
        let http = reqwest::Client::new();
        let url = format!("http://127.0.0.1:{port}{PATH}");
        let post = |body: serde_json::Value, session: Option<String>| {
            let mut request = http
                .post(&url)
                .bearer_auth(TOKEN)
                .header("accept", "application/json, text/event-stream")
                .header("mcp-protocol-version", "2025-06-18")
                .json(&body);
            if let Some(s) = session {
                request = request.header("mcp-session-id", s);
            }
            request.send()
        };
        let init = post(
            serde_json::json!({"jsonrpc": "2.0", "id": 1, "method": "initialize", "params": {"protocolVersion": "2025-06-18", "capabilities": {}, "clientInfo": {"name": "test", "title": "Claude", "version": "1"}}}),
            None,
        )
        .await
        .unwrap();
        let session = init
            .headers()
            .get("mcp-session-id")
            .map(|v| v.to_str().unwrap().to_owned());
        post(
            serde_json::json!({"jsonrpc": "2.0", "method": "notifications/initialized"}),
            session.clone(),
        )
        .await
        .unwrap();
        // A booking as its own task, so the test can answer for the user while the call waits.
        let book = |id: u32| {
            let call = post(
                serde_json::json!({"jsonrpc": "2.0", "id": id, "method": "tools/call", "params": {
                    "name": "mutatie_toevoegen",
                    "arguments": {
                        "soort": "geld_uitgegeven", "datum": "2026-11-06", "rekening": "1010", "omschrijving": "Parkeergarage",
                        "regels": [{"tegenrekening": "4550", "bedrag": 2}]
                    },
                    "_meta": {"progressToken": format!("boeking-{id}")}
                }}),
                session.clone(),
            );
            tokio::spawn(async move { call.await.unwrap().text().await.unwrap() })
        };
        let up = |known: usize| {
            let state = state.clone();
            async move {
                for _ in 0..200 {
                    if state.approvals.history(None).len() > known
                        && let Some(p) = state.approvals.list().first()
                    {
                        return p.id;
                    }
                    tokio::time::sleep(std::time::Duration::from_millis(10)).await;
                }
                panic!("no proposal came up");
            }
        };

        // Approved after a while: the call answers with the outcome, as a change without approval would.
        let call = book(2);
        let id = up(0).await;
        tokio::time::sleep(std::time::Duration::from_millis(500)).await;
        assert!(!call.is_finished(), "the call waits for the user");
        assert!(state.approvals.decide(id, true, crate::state::now_ms()));
        let body = call.await.unwrap();
        assert!(
            body.contains("notifications/progress")
                && body.contains(&format!("Voorstel {id} wacht")),
            "the client heard that the call waits: {body}"
        );
        let (is_error, text) = answer_of(body);
        assert!(!is_error, "{text}");
        assert!(
            text.contains("3908") && text.contains("Mutatie toegevoegd"),
            "{text}"
        );
        assert!(!text.contains("\"status\":\"wacht\""), "{text}");
        assert_eq!(seen.lock().unwrap().len(), 1, "booked once");

        // Refused: the call says so, and nothing goes out.
        let call = book(3);
        let id = up(1).await;
        assert!(state.approvals.decide(id, false, crate::state::now_ms()));
        let (is_error, text) = answer_of(call.await.unwrap());
        assert!(is_error && text.contains("geweigerd"), "{text}");
        assert_eq!(seen.lock().unwrap().len(), 1, "nothing more was sent");

        // The user takes longer than the setting allows: the call answers that the change waits and asks not to
        // call again; the change still runs after Goedkeuren.
        state.set_approval_wait(Some(std::time::Duration::from_secs(1)));
        let call = book(4);
        let id = up(2).await;
        let (is_error, text) = answer_of(call.await.unwrap());
        assert!(!is_error, "{text}");
        assert!(text.contains("\"status\":\"wacht\""), "{text}");
        assert!(text.contains(&format!("\"voorstel_id\":{id}")), "{text}");
        assert!(text.contains("binnen 1 seconde niet geantwoord"), "{text}");
        assert!(text.contains("niet opnieuw"), "{text}");
        assert_eq!(state.approvals.count(), 1, "the change still waits");
        // A client that gave up on the call and sends it again gets no second proposal: it hears which one waits.
        let (is_error, text) = answer_of(book(4).await.unwrap());
        assert!(is_error, "{text}");
        assert!(
            text.contains(&format!("als voorstel {id}")) && text.contains("geen tweede voorstel"),
            "{text}"
        );
        assert_eq!(state.approvals.count(), 1, "still one proposal");
        assert_eq!(seen.lock().unwrap().len(), 1, "and nothing went out");
        assert!(state.approvals.decide(id, true, crate::state::now_ms()));
        let record = settled(&state, id).await;
        assert_eq!(record.status, crate::approvals::Status::Done);
        assert_eq!(seen.lock().unwrap().len(), 2, "booked after Goedkeuren");

        // Through eb-mcp-bridge the call waits less than a minute whatever the setting (1 second in tests), so
        // Claude Desktop hears that the change waits before it gives up on the call.
        state.set_approval_wait(Some(std::time::Duration::from_secs(30)));
        let started = std::time::Instant::now();
        let call = http
            .post(&url)
            .bearer_auth(TOKEN)
            .header("accept", "application/json, text/event-stream")
            .header("mcp-protocol-version", "2025-06-18")
            .header("mcp-session-id", session.clone().unwrap())
            .header(crate::tools::BRIDGE_HEADER, "1")
            .json(&serde_json::json!({"jsonrpc": "2.0", "id": 6, "method": "tools/call", "params": {
                "name": "mutatie_toevoegen",
                "arguments": {
                    "soort": "geld_uitgegeven", "datum": "2026-11-06", "rekening": "1010", "omschrijving": "Parkeergarage",
                    "regels": [{"tegenrekening": "4550", "bedrag": 2}]
                }
            }}))
            .send()
            .await
            .unwrap();
        let (_, text) = answer_of(call.text().await.unwrap());
        assert!(
            text.contains("\"status\":\"wacht\"") && text.contains("binnen 1 seconde"),
            "{text}"
        );
        assert!(
            started.elapsed() < std::time::Duration::from_secs(10),
            "capped, not 30 s"
        );

        // Waiting off: the call answers at once, as before.
        state.set_approval_wait(None);
        let call = book(5);
        let (_, text) = answer_of(call.await.unwrap());
        assert!(
            text.contains("\"status\":\"wacht\"") && text.contains("Je hoeft niet te wachten"),
            "{text}"
        );
    }

    fn answer_of(body: String) -> (bool, String) {
        let answer = serde_json::from_str::<serde_json::Value>(&body)
            .ok()
            .unwrap_or_else(|| {
                body.lines()
                    .filter_map(|l| l.strip_prefix("data:"))
                    .filter_map(|d| serde_json::from_str::<serde_json::Value>(d.trim()).ok())
                    .find(|v| v.get("id").is_some())
                    .unwrap_or_else(|| panic!("no JSON-RPC answer in {body}"))
            });
        (
            answer["result"]["isError"] == true,
            answer["result"]["content"][0]["text"]
                .as_str()
                .unwrap_or_default()
                .to_owned(),
        )
    }

    /// A stand-in for e-Boekhouden with the calls a booking with an attachment needs: a mutatie with the
    /// description "Fout" fails, a file whose name begins with "weigeren" is refused by the archive. Every call
    /// that changes something is kept as (path, body).
    async fn eboekhouden_with_archive(
        seen: Arc<std::sync::Mutex<Vec<(String, serde_json::Value)>>>,
    ) -> String {
        use axum::routing::{get, post};
        let (mutaties, uploads, links) = (seen.clone(), seen.clone(), seen);
        let app = axum::Router::new()
            .route(
                "/v1/api/grootboekrekening/gridtable",
                get(|| async {
                    axum::Json(serde_json::json!({
                        "colMetadata": [{"name": "id"}, {"name": "code"}, {"name": "omschrijving"}, {"name": "categorie"}, {"name": "inactief"}],
                        "data": [[11, "1010", "Bank", "Betalingsmiddelen", false], [45, "4550", "Bankkosten", "Winst en Verlies", false]]
                    }))
                }),
            )
            .route(
                "/v1/api/btwinfo/all",
                get(|| async { axum::Json(serde_json::json!([{"code": "GEEN", "omschrijving": "Geen btw", "percentage": 0, "soort": ""}])) }),
            )
            .route(
                "/v1/api/mutatie",
                post(move |axum::Json(body): axum::Json<serde_json::Value>| {
                    let seen = mutaties.clone();
                    async move {
                        let fails = body["mutatie"]["omschrijving"] == "Fout";
                        seen.lock().unwrap().push(("mutatie".into(), body));
                        if fails {
                            (axum::http::StatusCode::BAD_REQUEST, axum::Json(serde_json::json!({"message": "Rekening ontbreekt"})))
                        } else {
                            (axum::http::StatusCode::OK, axum::Json(serde_json::json!({"mutNr": 3908, "mutId": 4770877556u64})))
                        }
                    }
                }),
            )
            .route(
                "/v1/api/folder/upload",
                post(move |axum::Json(body): axum::Json<serde_json::Value>| {
                    let seen = uploads.clone();
                    async move {
                        let refused = body["fileName"].as_str().unwrap_or_default().starts_with("weigeren");
                        seen.lock().unwrap().push(("folder/upload".into(), body));
                        axum::Json(if refused {
                            serde_json::json!({"errorMessage": "Dit bestandstype is niet toegestaan"})
                        } else {
                            serde_json::json!({"folderId": 77, "saved": true})
                        })
                    }
                }),
            )
            .route(
                "/v1/api/folderkoppel/koppel/item",
                post(move |axum::Json(body): axum::Json<serde_json::Value>| {
                    let seen = links.clone();
                    async move {
                        seen.lock().unwrap().push(("folderkoppel/koppel/item".into(), body));
                        axum::Json(serde_json::json!(true))
                    }
                }),
            );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        format!("http://127.0.0.1:{port}/v1/api/")
    }

    /// mutatie_toevoegen with a bijlage: one proposal that names the file, and after Goedkeuren the booking,
    /// the upload and the link in that order. A failed booking uploads nothing; a refused upload leaves the
    /// booking standing and says how to add only the file.
    #[tokio::test]
    async fn a_booking_can_bring_its_invoice_along() {
        use crate::accounts::{AccountInput, Rights, Store};
        let seen = Arc::new(std::sync::Mutex::new(Vec::new()));
        let jar = Arc::new(crate::state::testing::FakeJar::default());
        let state = Arc::new(crate::state::testing::state_with(
            jar.clone(),
            &eboekhouden_with_archive(seen.clone()).await,
        ));
        let account = state
            .accounts
            .add(AccountInput {
                label: "Studio Noord".into(),
                username: "lisa@studionoord.example".into(),
                store: Store::System,
                op_ref: None,
                op_title: None,
                op_vault: None,
                rights: Rights::ASK,
            })
            .unwrap();
        state.jar_put("sessie", vec![("auth-token".into(), "jwt".into())]);
        state.add_session(account.id, &account.label, "sessie");
        let dir = std::env::temp_dir().join(format!("ebmcp-bijlage-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        let factuur = dir.join("factuur-2026-0042.pdf");
        std::fs::write(&factuur, b"%PDF-1.4 factuur").unwrap();
        let geweigerd = dir.join("weigeren.exe");
        std::fs::write(&geweigerd, b"MZ").unwrap();

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let mcp = router(state.clone(), Arc::new(RwLock::new(TOKEN.to_owned())));
        tokio::spawn(async move { axum::serve(listener, mcp).await.unwrap() });
        let http = reqwest::Client::new();
        let url = format!("http://127.0.0.1:{port}{PATH}");
        let post = |body: serde_json::Value, session: Option<String>| {
            let mut request = http
                .post(&url)
                .bearer_auth(TOKEN)
                .header("accept", "application/json, text/event-stream")
                .header("mcp-protocol-version", "2025-06-18")
                .json(&body);
            if let Some(s) = session {
                request = request.header("mcp-session-id", s);
            }
            request.send()
        };
        let init = post(
            serde_json::json!({"jsonrpc": "2.0", "id": 1, "method": "initialize", "params": {"protocolVersion": "2025-06-18", "capabilities": {}, "clientInfo": {"name": "test", "title": "Claude", "version": "1"}}}),
            None,
        )
        .await
        .unwrap();
        let session = init
            .headers()
            .get("mcp-session-id")
            .map(|v| v.to_str().unwrap().to_owned());
        post(
            serde_json::json!({"jsonrpc": "2.0", "method": "notifications/initialized"}),
            session.clone(),
        )
        .await
        .unwrap();
        let book = |id: u32, omschrijving: &str, bijlage: &std::path::Path| {
            let call = post(
                serde_json::json!({"jsonrpc": "2.0", "id": id, "method": "tools/call", "params": {"name": "mutatie_toevoegen", "arguments": {
                    "soort": "geld_uitgegeven", "datum": "2026-11-06", "rekening": "1010", "omschrijving": omschrijving,
                    "regels": [{"tegenrekening": "4550", "bedrag": 2}], "bijlage": bijlage.to_string_lossy()
                }}}),
                session.clone(),
            );
            async move { answer_of(call.await.unwrap().text().await.unwrap()) }
        };
        let paths = || {
            seen.lock()
                .unwrap()
                .iter()
                .map(|(path, _)| path.clone())
                .collect::<Vec<_>>()
        };

        // A path that is not there is refused before the user is asked anything.
        let (is_error, text) = book(2, "Parkeergarage", &dir.join("weg.pdf")).await;
        assert!(is_error && text.contains("Geen bestand gevonden"), "{text}");
        assert!(
            state.approvals.history(None).is_empty(),
            "nothing was asked"
        );

        // One proposal that names the file; after Goedkeuren the booking, the upload and the link.
        let (_, text) = book(3, "Parkeergarage", &factuur).await;
        let id = waiting_id(&text);
        let proposal = state.approvals.list().into_iter().next().unwrap();
        assert!(
            proposal.lines.iter().any(
                |l| l.label == "Bijlage" && l.value.starts_with("factuur-2026-0042.pdf (1 kB)")
            ),
            "{:?}",
            proposal.lines
        );
        // Akkoord shows the file that goes along, as it does for an upload.
        let file = proposal.file.clone().expect("the proposal has its file");
        assert_eq!(
            (file.name.as_str(), file.kind.as_deref()),
            ("factuur-2026-0042.pdf", Some("application/pdf"))
        );
        let (_, sent) = state.approvals.waiting_file(id).unwrap();
        assert_eq!(
            &sent[..],
            b"%PDF-1.4 factuur",
            "the preview is what goes out"
        );
        assert!(paths().is_empty(), "nothing goes out before Goedkeuren");
        assert!(state.approvals.decide(id, true, crate::state::now_ms()));
        let record = settled(&state, id).await;
        assert_eq!(record.status, crate::approvals::Status::Done);
        assert_eq!(
            paths(),
            vec!["mutatie", "folder/upload", "folderkoppel/koppel/item"]
        );
        {
            let seen = seen.lock().unwrap();
            assert_eq!(seen[1].1["fileName"], "factuur-2026-0042.pdf");
            assert_eq!(seen[1].1["folderId"], 0, "the Basismap");
            assert_eq!(
                seen[2].1,
                serde_json::json!({"koppelId": 3908, "folders": [{"id": 77, "soort": "F"}], "koppelType": "MUT"})
            );
        }
        let result = state.approvals.get(id).unwrap().result.unwrap();
        assert_eq!(state.approvals.get(id).unwrap().record.note, None);
        assert_eq!(result["data"]["mutNr"], 3908);
        assert_eq!(
            result["data"]["bijlage"],
            serde_json::json!({"bestand_id": 77, "naam": "factuur-2026-0042.pdf", "gekoppeld_aan_mutatie": 3908})
        );

        // The booking fails: nothing is uploaded.
        seen.lock().unwrap().clear();
        let (_, text) = book(4, "Fout", &factuur).await;
        let id = waiting_id(&text);
        assert!(state.approvals.decide(id, true, crate::state::now_ms()));
        assert_eq!(
            settled(&state, id).await.status,
            crate::approvals::Status::Failed
        );
        assert_eq!(paths(), vec!["mutatie"], "no upload after a failed booking");

        // The archive refuses the file: the booking stands, and the answer says how to add only the file.
        seen.lock().unwrap().clear();
        let (_, text) = book(5, "Parkeergarage", &geweigerd).await;
        let id = waiting_id(&text);
        assert!(state.approvals.decide(id, true, crate::state::now_ms()));
        assert_eq!(
            settled(&state, id).await.status,
            crate::approvals::Status::Done
        );
        assert_eq!(paths(), vec!["mutatie", "folder/upload"]);
        let bijlage = state.approvals.get(id).unwrap().result.unwrap()["data"]["bijlage"].clone();
        assert_eq!(bijlage["gekoppeld_aan_mutatie"], serde_json::Value::Null);
        assert!(
            bijlage["fout"]
                .as_str()
                .unwrap()
                .contains("niet toegestaan"),
            "{bijlage}"
        );
        let let_op = bijlage["let_op"].as_str().unwrap();
        assert!(
            let_op.contains("Mutatie 3908 is geboekt")
                && let_op.contains("archief_uploaden en mutatie_nr 3908"),
            "{let_op}"
        );
        // The user hears it too: the record in the history is done, with what did not come of it.
        let note = settled(&state, id).await.note.unwrap();
        assert!(
            note.starts_with(
                "De boeking staat in e-Boekhouden, maar de bijlage is niet toegevoegd:"
            ) && note.contains("niet toegestaan"),
            "{note}"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// The proposal id of a "waiting" answer.
    /// factuur_verwerken: an invoice that is processed already, or not there, is refused before the user is
    /// asked. An unprocessed one gets one proposal; after Goedkeuren the one call that e-Boekhouden's own
    /// Verwerken makes goes out, never confirming a change to a mutatie that exists, and the answer has the
    /// mutatienummer. An invoice that was processed elsewhere while the proposal waited is not sent again.
    #[tokio::test]
    async fn an_unprocessed_invoice_can_be_processed() {
        use crate::accounts::{AccountInput, Rights, Store};
        use axum::routing::{get, post as on_post};
        use std::sync::atomic::{AtomicBool, Ordering};
        let seen = Arc::new(std::sync::Mutex::new(Vec::<serde_json::Value>::new()));
        let (done, elsewhere) = (
            Arc::new(AtomicBool::new(false)),
            Arc::new(AtomicBool::new(false)),
        );
        let (posted, sets_done, reads_done, reads_elsewhere) =
            (seen.clone(), done.clone(), done.clone(), elsewhere.clone());
        let app = axum::Router::new()
            .route(
                "/v1/api/grootboekrekening/gridtable",
                get(|| async {
                    axum::Json(serde_json::json!({
                        "colMetadata": [{"name": "id"}, {"name": "code"}, {"name": "omschrijving"}, {"name": "categorie"}, {"name": "inactief"}],
                        "data": [[11, "1010", "Bank", "Betalingsmiddelen", false], [13, "1300", "Debiteuren", "Debiteuren", false]]
                    }))
                }),
            )
            .route(
                "/v1/api/btwinfo/all",
                get(|| async { axum::Json(serde_json::json!([{"code": "GEEN", "omschrijving": "Geen btw", "percentage": 0, "soort": ""}])) }),
            )
            .route(
                "/v1/api/factuur/normaal/gridtable",
                get(move || {
                    let moment = |is: bool| if is { serde_json::json!("2026-11-25T10:00:00.5") } else { serde_json::Value::Null };
                    let (first, fourth) = (
                        moment(reads_done.load(Ordering::SeqCst)),
                        moment(reads_elsewhere.load(Ordering::SeqCst)),
                    );
                    async move {
                        axum::Json(serde_json::json!({
                            "colMetadata": [{"name": "id"}, {"name": "verwerkt"}, {"name": "datum"}, {"name": "nummer"}, {"name": "relatie"}, {"name": "bedragExcl"}, {"name": "bedragIncl"}],
                            "data": [
                                [73, first, "2026-11-24T00:00:00", "F00073", "Studio Noord B.V.", 100.0, 121.0],
                                [74, "2026-11-20T09:00:00", "2026-11-20T00:00:00", "F00074", "Studio Noord B.V.", 10.0, 12.1],
                                [75, null, "2026-11-21T00:00:00", "F00075", "Studio Noord B.V.", 20.0, 24.2],
                                [76, fourth, "2026-11-22T00:00:00", "F00076", "Studio Noord B.V.", 30.0, 36.3]
                            ],
                            "rowCount": 4, "offset": 0, "limit": 2000
                        }))
                    }
                }),
            )
            .route(
                "/v1/api/factuur/bulkverwerk",
                on_post(move |axum::Json(body): axum::Json<serde_json::Value>| {
                    let (posted, sets_done) = (posted.clone(), sets_done.clone());
                    async move {
                        let divergent = body["factuurIds"] == serde_json::json!([75]);
                        posted.lock().unwrap().push(body);
                        if divergent {
                            axum::Json(serde_json::json!({"verwerkt": 0, "errors": [], "invoicesWithDivergentGbid": 1}))
                        } else {
                            sets_done.store(true, Ordering::SeqCst);
                            axum::Json(serde_json::json!({"verwerkt": 1, "errors": [], "invoicesWithDivergentGbid": 0}))
                        }
                    }
                }),
            )
            .route(
                "/v1/api/mutatie/gridtable",
                get(|| async {
                    axum::Json(serde_json::json!({
                        "colMetadata": [{"name": "id"}, {"name": "mutatieNr"}, {"name": "soortValue"}, {"name": "factuur"}, {"name": "factId"}],
                        "data": [[4791797785u64, 10344, 2, "F00073", 73]],
                        "rowCount": 1, "offset": 0, "limit": 50
                    }))
                }),
            );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let api = format!(
            "http://127.0.0.1:{}/v1/api/",
            listener.local_addr().unwrap().port()
        );
        tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });

        let jar = Arc::new(crate::state::testing::FakeJar::default());
        let state = Arc::new(crate::state::testing::state_with(jar.clone(), &api));
        let account = state
            .accounts
            .add(AccountInput {
                label: "Studio Noord".into(),
                username: "lisa@studionoord.example".into(),
                store: Store::System,
                op_ref: None,
                op_title: None,
                op_vault: None,
                rights: Rights::ASK,
            })
            .unwrap();
        state.jar_put("sessie", vec![("auth-token".into(), "jwt".into())]);
        state.add_session(account.id, &account.label, "sessie");

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let mcp = router(state.clone(), Arc::new(RwLock::new(TOKEN.to_owned())));
        tokio::spawn(async move { axum::serve(listener, mcp).await.unwrap() });
        let http = reqwest::Client::new();
        let url = format!("http://127.0.0.1:{port}{PATH}");
        let post = |body: serde_json::Value, session: Option<String>| {
            let mut request = http
                .post(&url)
                .bearer_auth(TOKEN)
                .header("accept", "application/json, text/event-stream")
                .header("mcp-protocol-version", "2025-06-18")
                .json(&body);
            if let Some(s) = session {
                request = request.header("mcp-session-id", s);
            }
            request.send()
        };
        let init = post(
            serde_json::json!({"jsonrpc": "2.0", "id": 1, "method": "initialize", "params": {"protocolVersion": "2025-06-18", "capabilities": {}, "clientInfo": {"name": "test", "title": "Claude", "version": "1"}}}),
            None,
        )
        .await
        .unwrap();
        let session = init
            .headers()
            .get("mcp-session-id")
            .map(|v| v.to_str().unwrap().to_owned());
        post(
            serde_json::json!({"jsonrpc": "2.0", "method": "notifications/initialized"}),
            session.clone(),
        )
        .await
        .unwrap();
        let process = |call: u32, id: u64| {
            let sent = post(
                serde_json::json!({"jsonrpc": "2.0", "id": call, "method": "tools/call", "params": {"name": "factuur_verwerken", "arguments": {"id": id}}}),
                session.clone(),
            );
            async move { answer_of(sent.await.unwrap().text().await.unwrap()) }
        };

        // Processed already, or not an invoice of this administration: refused before the user is asked.
        let (is_error, text) = process(2, 74).await;
        assert!(
            is_error && text.contains("Factuur F00074 is al verwerkt op 20-11-2026"),
            "{text}"
        );
        let (is_error, text) = process(3, 99).await;
        assert!(
            is_error && text.contains("Factuur 99 staat niet bij de verkoopfacturen"),
            "{text}"
        );
        assert!(
            state.approvals.history(None).is_empty(),
            "nothing was asked"
        );

        // One proposal; after Goedkeuren the one call, unconfirmed, and the mutatienummer in the answer.
        let (_, text) = process(4, 73).await;
        let id = waiting_id(&text);
        let proposal = state.approvals.list().into_iter().next().unwrap();
        assert_eq!(proposal.title, "Factuur F00073 verwerken");
        assert!(
            proposal
                .lines
                .iter()
                .any(|l| l.label == "Debiteurenrekening" && l.value == "1300 Debiteuren"),
            "{:?}",
            proposal.lines
        );
        assert!(
            seen.lock().unwrap().is_empty(),
            "nothing goes out before Goedkeuren"
        );
        assert!(state.approvals.decide(id, true, crate::state::now_ms()));
        assert_eq!(
            settled(&state, id).await.status,
            crate::approvals::Status::Done
        );
        assert_eq!(
            *seen.lock().unwrap(),
            vec![serde_json::json!({"factuurIds": [73], "gbId": 13, "confirmedAction": false})]
        );
        let result = state.approvals.get(id).unwrap().result.unwrap();
        assert_eq!(
            result["data"],
            serde_json::json!({"id": 73, "nummer": "F00073", "verwerkt": true, "mutNr": 10344})
        );
        let (is_error, text) = process(5, 73).await;
        assert!(
            is_error && text.contains("Factuur F00073 is al verwerkt"),
            "{text}"
        );

        // e-Boekhouden says a mutatie that exists would change: EB MCP does not confirm that.
        seen.lock().unwrap().clear();
        let (_, text) = process(6, 75).await;
        let id = waiting_id(&text);
        assert!(state.approvals.decide(id, true, crate::state::now_ms()));
        assert_eq!(
            settled(&state, id).await.status,
            crate::approvals::Status::Failed
        );
        assert_eq!(
            *seen.lock().unwrap(),
            vec![serde_json::json!({"factuurIds": [75], "gbId": 13, "confirmedAction": false})]
        );

        // Processed elsewhere while the proposal waited: nothing goes out.
        seen.lock().unwrap().clear();
        let (_, text) = process(7, 76).await;
        let id = waiting_id(&text);
        elsewhere.store(true, Ordering::SeqCst);
        assert!(state.approvals.decide(id, true, crate::state::now_ms()));
        assert_eq!(
            settled(&state, id).await.status,
            crate::approvals::Status::Failed
        );
        assert!(seen.lock().unwrap().is_empty(), "nothing went out");
    }

    /// afschrift_inlezen: the file is read by EB MCP and put up as one proposal with its statement, also on an
    /// account that books without approval. The user changes it on the sheet; after Goedkeuren only the ticked
    /// lines go to e-Boekhouden, as a csv of EB MCP's own, through the upload, the hub and the import rules.
    /// A proposal that is sent back sends nothing and tells the client what the user wrote.
    #[tokio::test]
    async fn a_statement_is_read_in_as_the_user_left_it_on_the_sheet() {
        use crate::accounts::{AccountInput, Rights, Store};
        use axum::extract::ws::{Message as WsMessage, WebSocket, WebSocketUpgrade};
        use axum::response::IntoResponse;
        use axum::routing::{get, post as on_post};
        use base64::Engine;
        let seen = Arc::new(std::sync::Mutex::new(
            Vec::<(String, serde_json::Value)>::new(),
        ));
        let (uploads, jobs, rules) = (seen.clone(), seen.clone(), seen.clone());
        async fn hub(
            mut socket: WebSocket,
            jobs: Arc<std::sync::Mutex<Vec<(String, serde_json::Value)>>>,
        ) {
            let Some(Ok(WsMessage::Text(_))) = socket.recv().await else {
                return;
            };
            socket
                .send(WsMessage::Text("{}\u{1e}".into()))
                .await
                .unwrap();
            let Some(Ok(WsMessage::Text(call))) = socket.recv().await else {
                return;
            };
            let call: serde_json::Value =
                serde_json::from_str(call.as_str().trim_end_matches('\u{1e}')).unwrap();
            assert_eq!(call["target"], "import");
            jobs.lock()
                .unwrap()
                .push(("hub/ImportFile".into(), call["arguments"][0].clone()));
            let answer = format!(
                "{}\u{1e}{}\u{1e}{}\u{1e}",
                serde_json::json!({"type": 1, "target": "startImport", "arguments": [2]}),
                serde_json::json!({"type": 1, "target": "rowProcessed", "arguments": [{"rowsProcessed": 2}]}),
                serde_json::json!({"type": 1, "target": "done", "arguments": [{"dubbel": 1, "mogelijkDubbel": 0, "aangemaakt": 1, "createdImports": [468942710u64]}]})
            );
            socket.send(WsMessage::Text(answer.into())).await.unwrap();
        }
        let app = axum::Router::new()
            .route(
                "/v1/api/grootboekrekening/bankgiro",
                get(|| async {
                    axum::Json(serde_json::json!([
                        {"id": 11, "code": "1010", "omschrijving": "Bank", "inactief": false},
                        {"id": 18, "code": "1820", "omschrijving": "Credit card", "inactief": false}
                    ]))
                }),
            )
            .route(
                "/v1/api/importfile/uploadfile",
                on_post(move |axum::Json(body): axum::Json<serde_json::Value>| {
                    let uploads = uploads.clone();
                    async move {
                        uploads.lock().unwrap().push(("importfile/uploadfile".into(), body));
                        axum::Json(serde_json::json!({"fileId": 3148475, "fileFormat": "CSV_SEMIL", "customFileId": 1506486}))
                    }
                }),
            )
            .route(
                "/v1/api/importfile/csv/response",
                get(|axum::extract::RawQuery(query): axum::extract::RawQuery| async move {
                    assert_eq!(query.as_deref(), Some("customImportId=1506486"));
                    axum::Json(serde_json::json!({
                        "request": {"step": 0, "importfile": {"data": "QUJD", "name": "eb-mcp-kaart.csv", "size": 3, "type": "text/csv"}, "fileGuid": "g.csv", "sheet": 1, "startFromRow": 0, "importType": "AFSCHRIFT", "forAcc": false},
                        "response": {"requiredTargetColumns": ["Datum", "Omschrijving", "Bedrag"], "optionalTargetColumns": ["Credit/Debit", "Rekeningnummer"]}
                    }))
                }),
            )
            .route(
                "/v1/api/hub/ImportFile/negotiate",
                on_post(|| async { axum::Json(serde_json::json!({"negotiateVersion": 1, "connectionToken": "t1"})) }),
            )
            .route(
                "/v1/api/hub/ImportFile",
                get(move |upgrade: WebSocketUpgrade| {
                    let jobs = jobs.clone();
                    async move { upgrade.on_upgrade(move |socket| hub(socket, jobs)).into_response() }
                }),
            )
            .route(
                "/v1/api/import/verwerk",
                on_post(move |axum::Json(body): axum::Json<serde_json::Value>| {
                    let rules = rules.clone();
                    async move {
                        rules.lock().unwrap().push(("import/verwerk".into(), body));
                        axum::Json(serde_json::json!({"countImport": 1, "countMutatie": 0, "countErrors": 0}))
                    }
                }),
            );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let api = format!(
            "http://127.0.0.1:{}/v1/api/",
            listener.local_addr().unwrap().port()
        );
        tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });

        let jar = Arc::new(crate::state::testing::FakeJar::default());
        let state = Arc::new(crate::state::testing::state_with(jar.clone(), &api));
        // Booking goes without approval on this account: a statement asks all the same.
        let account = state
            .accounts
            .add(AccountInput {
                label: "Studio Noord".into(),
                username: "lisa@studionoord.example".into(),
                store: Store::System,
                op_ref: None,
                op_title: None,
                op_vault: None,
                rights: Rights::AUTO,
            })
            .unwrap();
        state.jar_put("sessie", vec![("auth-token".into(), "jwt".into())]);
        state.add_session(account.id, &account.label, "sessie");
        let dir = std::env::temp_dir().join(format!("ebmcp-afschrift-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        let file = dir.join("kaart.csv");
        std::fs::write(
            &file,
            "Kaart,Transactiedatum,Omschrijving,Bedrag in EUR\n1111,2026-10-27,KOSTEN TE LATE BETALING,\"-24,00\"\n1111,2026-10-26,BETALING ONTVANGEN - DANK U,\"2.000,04\"\n\n2222,2026-10-17,\"CURSOR; IDE\",\"-48,26\"\n1111,2026-06-07,LARAVEL FORGE,\"-17,42\"\n",
        )
        .unwrap();

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let mcp = router(state.clone(), Arc::new(RwLock::new(TOKEN.to_owned())));
        tokio::spawn(async move { axum::serve(listener, mcp).await.unwrap() });
        let http = reqwest::Client::new();
        let url = format!("http://127.0.0.1:{port}{PATH}");
        let post = |body: serde_json::Value, session: Option<String>| {
            let mut request = http
                .post(&url)
                .bearer_auth(TOKEN)
                .header("accept", "application/json, text/event-stream")
                .header("mcp-protocol-version", "2025-06-18")
                .json(&body);
            if let Some(s) = session {
                request = request.header("mcp-session-id", s);
            }
            request.send()
        };
        let init = post(
            serde_json::json!({"jsonrpc": "2.0", "id": 1, "method": "initialize", "params": {"protocolVersion": "2025-06-18", "capabilities": {}, "clientInfo": {"name": "test", "title": "Claude", "version": "1"}}}),
            None,
        )
        .await
        .unwrap();
        let session = init
            .headers()
            .get("mcp-session-id")
            .map(|v| v.to_str().unwrap().to_owned());
        post(
            serde_json::json!({"jsonrpc": "2.0", "method": "notifications/initialized"}),
            session.clone(),
        )
        .await
        .unwrap();
        let read_in = |call: u32, rekening: &str| {
            let sent = post(
                serde_json::json!({"jsonrpc": "2.0", "id": call, "method": "tools/call", "params": {"name": "afschrift_inlezen", "arguments": {
                    "pad": file.to_string_lossy(), "rekening": rekening,
                    "overslaan": [{"datum_tot_en_met": "2026-06-07", "reden": "al geboekt"}, {"omschrijving_bevat": "BETALING ONTVANGEN"}]
                }}}),
                session.clone(),
            );
            async move { answer_of(sent.await.unwrap().text().await.unwrap()) }
        };
        let paths = || {
            seen.lock()
                .unwrap()
                .iter()
                .map(|(path, _)| path.clone())
                .collect::<Vec<_>>()
        };

        // An account e-Boekhouden does not offer for a statement: refused before the user is asked.
        let (is_error, text) = read_in(2, "4550").await;
        assert!(
            is_error && text.contains("Het biedt aan: 1010 Bank, 1820 Credit card"),
            "{text}"
        );
        assert!(
            state.approvals.history(None).is_empty(),
            "nothing was asked"
        );

        // One proposal with its statement; nothing went out.
        let (_, text) = read_in(3, "1820").await;
        let id = waiting_id(&text);
        let proposal = state.approvals.list().into_iter().next().unwrap();
        assert_eq!(proposal.title, "Afschrift inlezen: kaart.csv");
        assert!(proposal.danger, "a statement is never a plain change");
        assert_eq!(
            proposal.statement,
            Some(crate::statement::Info {
                file_name: "kaart.csv".into(),
                lines: 4,
                included: 2
            })
        );
        assert!(paths().is_empty(), "nothing goes out before Goedkeuren");
        // The user unticks one of the two lines and brings back the one a rule left out.
        let sheet = state
            .approvals
            .statement_edit(
                id,
                crate::statement::Edit::Tick {
                    lines: vec![2],
                    included: false,
                },
            )
            .unwrap()
            .unwrap();
        assert_eq!(sheet.totals.included, 1);
        state
            .approvals
            .statement_edit(
                id,
                crate::statement::Edit::Tick {
                    lines: vec![3],
                    included: true,
                },
            )
            .unwrap()
            .unwrap();
        assert!(state.approvals.decide(id, true, crate::state::now_ms()));
        assert_eq!(
            settled(&state, id).await.status,
            crate::approvals::Status::Done
        );
        assert_eq!(
            paths(),
            vec!["importfile/uploadfile", "hub/ImportFile", "import/verwerk"]
        );
        {
            let seen = seen.lock().unwrap();
            let upload = &seen[0].1;
            let csv = String::from_utf8(
                base64::engine::general_purpose::STANDARD
                    .decode(upload["fileData"].as_str().unwrap())
                    .unwrap(),
            )
            .unwrap();
            // Only the lines the user left ticked, in the order of the file.
            assert_eq!(
                csv,
                "Datum;Omschrijving;Bedrag\r\n26-10-2026;\"BETALING ONTVANGEN - DANK U\";2000,04\r\n17-10-2026;\"CURSOR; IDE\";-48,26\r\n"
            );
            assert_eq!(upload["fileName"], "eb-mcp-kaart.csv");
            assert_eq!(upload["fileSize"], csv.len());
            assert_eq!(upload["fileType"], "text/csv");
            assert_eq!(
                seen[1].1,
                serde_json::json!({
                    "step": 0, "importfile": {"name": "eb-mcp-kaart.csv", "type": "text/csv"}, "fileGuid": "g.csv", "sheet": 1, "startFromRow": 2,
                    "importType": "AFSCHRIFT", "forAcc": false, "customImportFileId": 1506486,
                    "importFileRequest": {"importFileId": 3148475, "ontdubbelen": true, "selectedGb": 18},
                    "mappedColumns": ["Datum", "Omschrijving", "Bedrag"]
                })
            );
            assert_eq!(seen[2].1, serde_json::json!({"importIds": [468942710u64]}));
        }
        let detail = state.approvals.get(id).unwrap();
        let data = &detail.result.as_ref().unwrap()["data"];
        assert_eq!(
            (
                &data["regels_gestuurd"],
                &data["ingelezen"],
                &data["dubbel_overgeslagen"],
                &data["onverwerkt"]
            ),
            (
                &serde_json::json!(2),
                &serde_json::json!(1),
                &serde_json::json!(1),
                &serde_json::json!(1)
            )
        );
        // One line was there already: the history says so, as the client hears it.
        assert!(
            detail
                .record
                .note
                .as_deref()
                .unwrap()
                .contains("herkende 1 regel als al aanwezig")
        );
        // The history shows what the user approved, not what the client proposed.
        assert!(
            detail
                .record
                .proposal
                .lines
                .iter()
                .any(|l| l.label == "Gaat mee" && l.value.starts_with("2 regels")),
            "{:?}",
            detail.record.proposal.lines
        );

        // Sent back with a remark: nothing goes out, and the record says what the user wrote.
        seen.lock().unwrap().clear();
        let (_, text) = read_in(4, "1010").await;
        let id = waiting_id(&text);
        let said = state.approvals.give_back(
            id,
            "Dit hoort op 1820",
            |remark, statement| {
                format!(
                    "terug: {remark}; rekening {}",
                    statement.unwrap().as_args()["rekening"]
                )
            },
            crate::state::now_ms(),
        );
        assert_eq!(said, Some(true));
        let record = settled(&state, id).await;
        assert_eq!(record.status, crate::approvals::Status::Returned);
        assert_eq!(record.remark.as_deref(), Some("Dit hoort op 1820"));
        assert_eq!(
            record.error.as_deref(),
            Some("terug: Dit hoort op 1820; rekening \"1010\"")
        );
        assert!(paths().is_empty(), "nothing went out");
        let _ = std::fs::remove_dir_all(&dir);
    }

    fn waiting_id(text: &str) -> u64 {
        let value: serde_json::Value =
            serde_json::from_str(text).unwrap_or_else(|_| panic!("not JSON: {text}"));
        assert_eq!(value["status"], "wacht", "{text}");
        value["voorstel_id"].as_u64().unwrap()
    }

    /// The MCP entry in the request log that asked for proposal `id`.
    fn mcp_entry(state: &AppState, id: u64) -> crate::reqlog::McpEntry {
        let log_id = state.approvals.get(id).unwrap().log_id.unwrap();
        match state.log.get(log_id) {
            Some(crate::reqlog::Entry::Mcp(entry)) => {
                assert_eq!(entry.proposal, Some(id));
                entry
            }
            other => panic!("no MCP entry for proposal {id}: {other:?}"),
        }
    }

    /// Waits for the background run of an answered proposal to end (its record and its MCP entry in the
    /// request log), and gives its record.
    async fn settled(state: &AppState, id: u64) -> crate::approvals::Record {
        use crate::approvals::Status;
        use crate::reqlog::Outcome;
        for _ in 0..500 {
            if let Some(detail) = state.approvals.get(id)
                && !matches!(detail.record.status, Status::Waiting | Status::Running)
                && let Some(crate::reqlog::Entry::Mcp(entry)) =
                    detail.log_id.and_then(|log_id| state.log.get(log_id))
                && !matches!(entry.outcome, Outcome::Waiting | Outcome::Running)
            {
                return detail.record;
            }
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        }
        panic!("proposal {id} did not settle");
    }

    /// What the stand-in for e-Boekhouden below was asked to change, in order.
    type Changes = Arc<std::sync::Mutex<Vec<String>>>;

    /// A stand-in for e-Boekhouden with a mutatie, two archive files (one linked) and a template in the editor.
    async fn books_mock(changes: Changes) -> String {
        use axum::extract::Path;
        use axum::routing::{delete, get, post};
        use serde_json::json;
        let note = |changes: &Changes, what: String| changes.lock().unwrap().push(what);
        let (c1, c2, c3) = (changes.clone(), changes.clone(), changes.clone());
        let app = axum::Router::new()
            .route("/v1/api/mutatie/nr/16/model", get(|| async { axum::Json(json!({"mutatie": {"nr": 16, "datum": "2026-11-11T00:00:00", "omschrijving": "Proef", "soort": 6}, "mutatieRegels": []})) }))
            .route(
                "/v1/api/mutatie/gridtable",
                get(|| async {
                    axum::Json(json!({"colMetadata": [{"name": "id", "readerIndex": 0}, {"name": "mutatieNr", "readerIndex": 1}, {"name": "soort", "readerIndex": 2}, {"name": "bedrag", "readerIndex": 3}],
                                      "data": [[777, 16, "Geld uit", 2.42]]}))
                }),
            )
            .route(
                "/v1/api/mutatie/bulk/delete",
                post(move |axum::Json(body): axum::Json<serde_json::Value>| {
                    let changes = c1.clone();
                    async move {
                        note(&changes, format!("delete mutaties {body}"));
                        axum::Json(json!({"removedIds": body, "errorMessages": [], "notFoundIds": []}))
                    }
                }),
            )
            .route(
                // The files linked to mutatie 16; mutaties 17 and 18 have none. Any other
                // query is an error, so the tool must ask exactly as e-Boekhouden's archive grid does.
                "/v1/api/folder/gekoppeldgridtable",
                get(|axum::extract::Query(q): axum::extract::Query<std::collections::HashMap<String, String>>| async move {
                    let asked = |key: &str| q.get(key).map(String::as_str);
                    if asked("koppelSoort") != Some("MUT") || asked("sortDirection") != Some("0") {
                        return axum::http::StatusCode::BAD_REQUEST.into_response();
                    }
                    match asked("koppelId") {
                        Some("16") => axum::Json(json!({
                            "colMetadata": [{"name": "id"}, {"name": "koppelId"}, {"name": "naam"}, {"name": "soort"}, {"name": "datum"}, {"name": "grootte"}, {"name": "guid"}],
                            "data": [[5, 16, "bon-5.jpg", "F", "2026-11-03T10:00:00", 4, "0f3c"]],
                            "rowCount": 1
                        }))
                        .into_response(),
                        // As the real API answers for a mutatie without files (seen 2026-11-24).
                        Some("17") => axum::Json(json!({"colMetadata": [{"name": "id"}, {"name": "koppelId"}, {"name": "naam"}, {"name": "soort"}, {"name": "datum"}, {"name": "grootte"}, {"name": "guid"}], "data": [], "rowCount": 0})).into_response(),
                        Some("18") => axum::http::StatusCode::NO_CONTENT.into_response(),
                        _ => axum::http::StatusCode::BAD_REQUEST.into_response(),
                    }
                }),
            )
            .route(
                "/v1/api/folder/{id}/download",
                get(|Path(id): Path<u64>| async move {
                    // File 66 is a script someone put in the archive; every other file is a photo of a receipt.
                    if id == 66 {
                        return (
                            [(axum::http::header::CONTENT_DISPOSITION, "attachment; filename=start.command".to_owned())],
                            b"#!/bin/sh\n".to_vec(),
                        );
                    }
                    (
                        [(axum::http::header::CONTENT_DISPOSITION, format!("attachment; filename=bon-{id}.jpg; filename*=UTF-8''bon-{id}.jpg"))],
                        vec![0xFFu8, 0xD8, 0xFF, 0xE0],
                    )
                }),
            )
            .route(
                "/v1/api/folder/{id}",
                get(|Path(id): Path<u64>| async move { axum::Json(json!({"id": id, "naam": format!("bon-{id}.pdf"), "soort": "F", "isDeleted": id == 3, "koppelCount": 0})) }).delete(
                    move |Path(id): Path<u64>| {
                        let changes = c2.clone();
                        async move {
                            note(&changes, format!("delete file {id}"));
                            axum::Json(json!(true))
                        }
                    },
                ),
            )
            .route(
                "/v1/api/folder/{id}/koppel",
                get(|Path(id): Path<u64>| async move {
                    // File 2 is linked to a mutatie; the API gives lists.
                    axum::Json(json!({"koppelImport": [], "koppelMutatie": if id == 2 { json!([{"mutNr": 16}]) } else { json!([]) }, "koppelOfferte": [], "koppelRelatie": []}))
                }),
            )
            .route(
                // Folder 7 holds a subfolder and 120 files. Like the real API it gives the whole folder, oldest
                // first, whatever offset and limit say (seen on 2026-11-28).
                "/v1/api/folder/{id}/filelist",
                get(|Path(id): Path<u64>| async move {
                    if id != 7 {
                        return axum::http::StatusCode::NO_CONTENT.into_response();
                    }
                    let mut rows = vec![json!({"datum": "2024-04-08T07:07:09.737", "id": 70, "isDeleted": false, "koppelCount": 0, "naam": "2024", "parentId": 7, "soort": "D"})];
                    rows.extend((0..120u64).map(|i| json!({"datum": format!("2026-{:02}-{:02}T10:00:00.5", 1 + i / 28, 1 + i % 28), "id": 1000 + i, "isDeleted": false, "koppelCount": 1, "naam": format!("bon-{i}.pdf"), "parentId": 7, "size": 4, "soort": "F", "dateDone": "2026-11-03T12:05:25.863"})));
                    axum::Json(json!(rows)).into_response()
                }),
            )
            .route("/v1/api/factuursjabloon/9", get(|| async { axum::Json(json!({"id": 9, "naam": "Factuursjabloon", "inactief": false, "type": "E"})) }))
            .route("/v1/api/factuursjabloon/9/language", get(|| async { axum::Json(json!("NL")) }))
            .route(
                "/v1/api/factuursjabloon/editor/9/NL",
                get(|| async { (axum::http::StatusCode::FOUND, [(axum::http::header::LOCATION, "/editor/?sessionHash=abc123")]) }),
            )
            .route(
                "/editor/api/session/abc123",
                get(|headers: HeaderMap| async move {
                    if !headers.get("cookie").and_then(|v| v.to_str().ok()).is_some_and(|c| c.contains("auth-token=jwt")) {
                        return axum::http::StatusCode::INTERNAL_SERVER_ERROR.into_response();
                    }
                    axum::Json(json!({"sessionKey": "geheim", "sjabloon": {"sessionHash": "ouder", "elements": [{"id": 1, "tag": "text", "x": 1, "y": 2, "width": 3, "height": 4, "content": "<h1>FACTUUR</h1>"}], "documentDefinition": {"width": 840}}})).into_response()
                }),
            )
            .route("/editor/api/sjabloon/codes/abc123", get(|| async { axum::Json(json!([{"category": "Factuur", "code": "[NUMMER]", "description": "Het factuurnummer"}])) }))
            .route(
                "/editor/api/session/end/abc123",
                post(move |axum::Json(body): axum::Json<serde_json::Value>| {
                    let changes = c3.clone();
                    async move {
                        note(&changes, format!("editor end save={} hash={}", body["saveChanges"], body["saveData"]["sessionHash"]));
                        ""
                    }
                }),
            )
            .route("/v1/api/folder/x", delete(|| async { "" }));
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        format!("http://127.0.0.1:{port}/v1/api/")
    }

    #[tokio::test]
    async fn the_files_of_a_mutatie_are_listed_and_saved_on_a_read_only_account() {
        use crate::accounts::{AccountInput, Rights, Store};
        let changes: Changes = Arc::default();
        let jar = Arc::new(crate::state::testing::FakeJar::default());
        let state = Arc::new(crate::state::testing::state_with(
            jar,
            &books_mock(changes.clone()).await,
        ));
        let account = state
            .accounts
            .add(AccountInput {
                label: "Studio Noord".into(),
                username: "lisa@studionoord.example".into(),
                store: Store::System,
                op_ref: None,
                op_title: None,
                op_vault: None,
                rights: Rights::OFF,
            })
            .unwrap();
        state.jar_put("sessie", vec![("auth-token".into(), "jwt".into())]);
        state.add_session(account.id, &account.label, "sessie");

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let mcp = router(state.clone(), Arc::new(RwLock::new(TOKEN.to_owned())));
        tokio::spawn(async move { axum::serve(listener, mcp).await.unwrap() });
        let http = reqwest::Client::new();
        let url = format!("http://127.0.0.1:{port}{PATH}");
        let post = |body: serde_json::Value, session: Option<String>| {
            let mut request = http
                .post(&url)
                .bearer_auth(TOKEN)
                .header("accept", "application/json, text/event-stream")
                .header("mcp-protocol-version", "2025-06-18")
                .json(&body);
            if let Some(s) = session {
                request = request.header("mcp-session-id", s);
            }
            request.send()
        };
        let init = post(
            serde_json::json!({"jsonrpc": "2.0", "id": 1, "method": "initialize", "params": {"protocolVersion": "2025-06-18", "capabilities": {}, "clientInfo": {"name": "test", "version": "1"}}}),
            None,
        )
        .await
        .unwrap();
        let session = init
            .headers()
            .get("mcp-session-id")
            .map(|v| v.to_str().unwrap().to_owned());
        post(
            serde_json::json!({"jsonrpc": "2.0", "method": "notifications/initialized"}),
            session.clone(),
        )
        .await
        .unwrap();
        let call = |tool: &'static str, arguments: serde_json::Value| {
            let request = post(
                serde_json::json!({"jsonrpc": "2.0", "id": 9, "method": "tools/call", "params": {"name": tool, "arguments": arguments}}),
                session.clone(),
            );
            async move {
                let body = request.await.unwrap().text().await.unwrap();
                let answer = serde_json::from_str::<serde_json::Value>(&body)
                    .ok()
                    .unwrap_or_else(|| {
                        body.lines()
                            .filter_map(|l| l.strip_prefix("data:"))
                            .filter_map(|d| {
                                serde_json::from_str::<serde_json::Value>(d.trim()).ok()
                            })
                            .find(|v| v.get("id").is_some())
                            .unwrap_or_else(|| panic!("no JSON-RPC answer in {body}"))
                    });
                (
                    answer["result"]["isError"] == true,
                    answer["result"]["content"][0]["text"]
                        .as_str()
                        .unwrap_or_default()
                        .to_owned(),
                )
            }
        };

        // Listing asks by mutatienummer with koppelSoort MUT (the mock refuses anything else).
        let (is_error, text) = call("mutatie_bijlagen", serde_json::json!({"nr": 16})).await;
        assert!(!is_error, "{text}");
        let answer: serde_json::Value = serde_json::from_str(&text).unwrap();
        assert_eq!(
            answer["data"]["data"],
            serde_json::json!([{"id": 5, "naam": "bon-5.jpg", "datum": "2026-11-03T10:00:00", "grootte": 4}])
        );
        assert_eq!(answer["bron"], "folder/gekoppeldgridtable");
        // A mutatie without files: an empty list, not an error. Also when the answer has no body at all.
        for nr in [17, 18] {
            let (is_error, text) = call("mutatie_bijlagen", serde_json::json!({"nr": nr})).await;
            assert!(!is_error, "{text}");
            let answer: serde_json::Value = serde_json::from_str(&text).unwrap();
            assert_eq!(answer["data"]["data"], serde_json::json!([]), "{nr}");
            assert_eq!(answer["rijen"], 0, "{nr}");
        }

        // The archive pages itself, since e-Boekhouden gives the whole folder: limit and offset work, newest first.
        let (is_error, text) = call(
            "digitaal_archief",
            serde_json::json!({"map_id": 7, "limit": 5}),
        )
        .await;
        assert!(!is_error, "{text}");
        let answer: serde_json::Value = serde_json::from_str(&text).unwrap();
        assert_eq!(answer["bron"], "folder/7/filelist");
        assert_eq!(answer["rijen"], 5);
        assert_eq!(answer["data"]["totaal"], 120);
        assert_eq!(answer["data"]["volgende_offset"], 5);
        assert_eq!(
            answer["data"]["mappen"],
            serde_json::json!([{"id": 70, "naam": "2024"}])
        );
        assert_eq!(answer["data"]["data"][0]["id"], 1119);
        let (_, text) = call(
            "digitaal_archief",
            serde_json::json!({"map_id": 7, "limit": 50, "offset": 100}),
        )
        .await;
        let answer: serde_json::Value = serde_json::from_str(&text).unwrap();
        assert_eq!(answer["rijen"], 20);
        assert!(answer["data"]["volgende_offset"].is_null());
        assert_eq!(answer["data"]["data"][19]["id"], 1000);
        let (_, text) = call(
            "digitaal_archief",
            serde_json::json!({"map_id": 7, "zoek": "BON-11"}),
        )
        .await;
        let answer: serde_json::Value = serde_json::from_str(&text).unwrap();
        assert_eq!(answer["data"]["totaal"], 11);
        let (is_error, text) = call(
            "digitaal_archief",
            serde_json::json!({"map_id": 7, "limit": 0}),
        )
        .await;
        assert!(is_error, "{text}");

        // Downloading saves the file in the folder given, never over another one, and answers where it is.
        let dir = std::env::temp_dir().join(format!("ebmcp-bijlage-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        for want in ["bon-5.jpg", "bon-5 (2).jpg"] {
            let (is_error, text) = call(
                "bijlage_downloaden",
                serde_json::json!({"id": 5, "map": dir.to_str().unwrap()}),
            )
            .await;
            assert!(!is_error, "{text}");
            let saved = &serde_json::from_str::<serde_json::Value>(&text).unwrap()["data"];
            assert_eq!(saved["bestandsnaam"], want);
            assert_eq!(saved["content_type"], "image/jpeg");
            assert_eq!(saved["bytes"], 4);
            assert_eq!(saved["pad"], dir.join(want).to_str().unwrap());
            assert_eq!(
                std::fs::read(dir.join(want)).unwrap(),
                [0xFF, 0xD8, 0xFF, 0xE0]
            );
        }
        let (is_error, text) = call(
            "bijlage_downloaden",
            serde_json::json!({"id": 5, "map": "Downloads"}),
        )
        .await;
        assert!(is_error && text.contains("volledig pad"), "{text}");
        // A file that is no document is refused in a folder the client named, and nothing is written there.
        let before = std::fs::read_dir(&dir).unwrap().count();
        let (is_error, text) = call(
            "bijlage_downloaden",
            serde_json::json!({"id": 66, "map": dir.to_str().unwrap()}),
        )
        .await;
        assert!(
            is_error && text.contains("start.command") && text.contains("Laat map weg"),
            "{text}"
        );
        assert_eq!(std::fs::read_dir(&dir).unwrap().count(), before);
        std::fs::remove_dir_all(&dir).unwrap();

        // Viewing returns the facts as text and the photo itself as an image, and saves nothing.
        let view = |arguments: serde_json::Value| {
            let request = post(
                serde_json::json!({"jsonrpc": "2.0", "id": 10, "method": "tools/call", "params": {"name": "bijlage_bekijken", "arguments": arguments}}),
                session.clone(),
            );
            async move {
                let body = request.await.unwrap().text().await.unwrap();
                serde_json::from_str::<serde_json::Value>(&body)
                    .ok()
                    .unwrap_or_else(|| {
                        body.lines()
                            .filter_map(|l| l.strip_prefix("data:"))
                            .filter_map(|d| {
                                serde_json::from_str::<serde_json::Value>(d.trim()).ok()
                            })
                            .find(|v| v.get("id").is_some())
                            .unwrap_or_else(|| panic!("no JSON-RPC answer in {body}"))
                    })["result"]
                    .clone()
            }
        };
        let answer = view(serde_json::json!({"id": 5})).await;
        assert_ne!(answer["isError"], true, "{answer}");
        let info: serde_json::Value =
            serde_json::from_str(answer["content"][0]["text"].as_str().unwrap()).unwrap();
        assert_eq!(info["data"]["bestandsnaam"], "bon-5.jpg");
        assert_eq!(info["data"]["content_type"], "image/jpeg");
        assert_eq!(answer["content"][1]["type"], "image");
        assert_eq!(answer["content"][1]["mimeType"], "image/jpeg");
        assert_eq!(answer["content"][1]["data"], "/9j/4A==");
        // A file that is no picture or pdf is refused, without its bytes.
        let answer = view(serde_json::json!({"id": 66})).await;
        assert_eq!(answer["isError"], true, "{answer}");
        assert!(
            answer["content"][0]["text"]
                .as_str()
                .unwrap()
                .contains("start.command"),
            "{answer}"
        );
        assert_eq!(answer["content"].as_array().unwrap().len(), 1);

        // Both are reads: no approval, and nothing changed at e-Boekhouden.
        assert_eq!(state.approvals.count(), 0);
        assert!(changes.lock().unwrap().is_empty());
    }

    #[tokio::test]
    async fn deleting_follows_its_own_level_and_reading_a_template_saves_nothing() {
        use crate::accounts::{AccountInput, Level, Rights, Store};
        let changes: Changes = Arc::default();
        let jar = Arc::new(crate::state::testing::FakeJar::default());
        let state = Arc::new(crate::state::testing::state_with(
            jar,
            &books_mock(changes.clone()).await,
        ));
        let input = |mode: Rights| AccountInput {
            label: "Studio Noord".into(),
            username: "lisa@studionoord.example".into(),
            store: Store::System,
            op_ref: None,
            op_title: None,
            op_vault: None,
            rights: mode,
        };
        let account = state.accounts.add(input(Rights::OFF)).unwrap();
        state.jar_put("sessie", vec![("auth-token".into(), "jwt".into())]);
        state.add_session(account.id, &account.label, "sessie");

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let mcp = router(state.clone(), Arc::new(RwLock::new(TOKEN.to_owned())));
        tokio::spawn(async move { axum::serve(listener, mcp).await.unwrap() });
        let http = reqwest::Client::new();
        let url = format!("http://127.0.0.1:{port}{PATH}");
        let post = |body: serde_json::Value, session: Option<String>| {
            let mut request = http
                .post(&url)
                .bearer_auth(TOKEN)
                .header("accept", "application/json, text/event-stream")
                .header("mcp-protocol-version", "2025-06-18")
                .json(&body);
            if let Some(s) = session {
                request = request.header("mcp-session-id", s);
            }
            request.send()
        };
        let init = post(
            serde_json::json!({"jsonrpc": "2.0", "id": 1, "method": "initialize", "params": {"protocolVersion": "2025-06-18", "capabilities": {}, "clientInfo": {"name": "test", "version": "1"}}}),
            None,
        )
        .await
        .unwrap();
        let session = init
            .headers()
            .get("mcp-session-id")
            .map(|v| v.to_str().unwrap().to_owned());
        post(
            serde_json::json!({"jsonrpc": "2.0", "method": "notifications/initialized"}),
            session.clone(),
        )
        .await
        .unwrap();
        let call = |tool: &'static str, arguments: serde_json::Value| {
            let request = post(
                serde_json::json!({"jsonrpc": "2.0", "id": 9, "method": "tools/call", "params": {"name": tool, "arguments": arguments}}),
                session.clone(),
            );
            async move {
                let body = request.await.unwrap().text().await.unwrap();
                let answer = serde_json::from_str::<serde_json::Value>(&body)
                    .ok()
                    .unwrap_or_else(|| {
                        body.lines()
                            .filter_map(|l| l.strip_prefix("data:"))
                            .filter_map(|d| {
                                serde_json::from_str::<serde_json::Value>(d.trim()).ok()
                            })
                            .find(|v| v.get("id").is_some())
                            .unwrap_or_else(|| panic!("no JSON-RPC answer in {body}"))
                    });
                (
                    answer["result"]["isError"] == true,
                    answer["result"]["content"][0]["text"]
                        .as_str()
                        .unwrap_or_default()
                        .to_owned(),
                )
            }
        };
        // Answers the one proposal that is up, after checking it is marked as not undoable, and waits for its
        // background run to end.
        let decide = |approve: bool, title: &'static str| {
            let state = state.clone();
            async move {
                let list = state.approvals.list();
                assert_eq!(list.len(), 1, "{list:?}");
                let proposal = list.into_iter().next().unwrap();
                assert_eq!(proposal.title, title);
                assert!(proposal.danger, "{title} must be shown as not undoable");
                assert!(state.approvals.decide(proposal.id, approve, 1));
                settled(&state, proposal.id).await;
                proposal
            }
        };
        let made = || changes.lock().unwrap().clone();

        // A read-only account: the new tools are refused before anything is asked or sent.
        for (tool, arguments) in [
            ("mutatie_verwijderen", serde_json::json!({"nr": 16})),
            ("archief_verwijderen", serde_json::json!({"bestand_id": 1})),
            (
                "sjabloon_verwijderen",
                serde_json::json!({"soort": "factuur", "id": 9}),
            ),
            (
                "factuur_mailen",
                serde_json::json!({"id": 1, "aan": "jan@example.com"}),
            ),
            ("offerte_verwijderen", serde_json::json!({"id": 1})),
        ] {
            let (is_error, text) = call(tool, arguments).await;
            assert!(is_error && text.contains("alleen-lezen"), "{tool}: {text}");
        }
        assert_eq!(state.approvals.count(), 0);
        assert!(made().is_empty());

        // An account that needs no approval for ordinary changes still asks before a mutatie is deleted.
        state
            .accounts
            .update(account.id, input(Rights::AUTO))
            .unwrap();
        let (is_error, text) = call("mutatie_verwijderen", serde_json::json!({"nr": 16})).await;
        assert!(!is_error, "{text}");
        let id = waiting_id(&text);
        assert!(made().is_empty(), "nothing is deleted before the answer");
        let proposal = decide(false, "Mutatie 16 verwijderen").await;
        assert_eq!(proposal.id, id);
        assert_eq!(
            settled(&state, id).await.status,
            crate::approvals::Status::Refused
        );
        assert!(
            proposal.lines.iter().any(|l| l.value.contains("afgeraden")),
            "{:?}",
            proposal.lines
        );
        assert!(made().is_empty(), "refused: nothing was deleted");
        let (is_error, text) = call("mutatie_verwijderen", serde_json::json!({"nr": 16})).await;
        assert!(!is_error, "{text}");
        let id = waiting_id(&text);
        assert!(made().is_empty(), "nothing is deleted before the answer");
        decide(true, "Mutatie 16 verwijderen").await;
        assert_eq!(
            made(),
            vec!["delete mutaties [777]"],
            "by the id the list gives for that number"
        );
        let (is_error, status) =
            call("akkoord_status", serde_json::json!({"voorstel_id": id})).await;
        assert!(!is_error, "{status}");
        let status: serde_json::Value = serde_json::from_str(&status).unwrap();
        assert_eq!(status["status"], "uitgevoerd");
        assert_eq!(status["resultaat"]["gedaan"], "Mutatie verwijderd");
        assert!(
            status["regels"]
                .as_array()
                .unwrap()
                .iter()
                .any(|l| l["value"].as_str().unwrap().contains("afgeraden")),
            "{status}"
        );

        // Deleting has a level of its own. Set to go without approval, a file is deleted at once.
        let deleting = |delete: Level| {
            state
                .accounts
                .update(
                    account.id,
                    input(Rights {
                        delete,
                        ..Rights::AUTO
                    }),
                )
                .unwrap();
        };
        deleting(Level::Auto);
        let (is_error, text) =
            call("archief_verwijderen", serde_json::json!({"bestand_id": 1})).await;
        assert!(!is_error, "{text}");
        assert_eq!(made().last().unwrap(), "delete file 1");
        // Turned off, it is refused by name while booking still goes; nothing is sent.
        deleting(Level::Off);
        let (is_error, text) =
            call("archief_verwijderen", serde_json::json!({"bestand_id": 2})).await;
        assert!(
            is_error && text.contains("staat verwijderen niet toe"),
            "{text}"
        );
        assert_eq!(made().len(), 2, "nothing was deleted");
        // With approval, the file waits, with a warning for what still hangs on it.
        deleting(Level::Ask);
        let (is_error, text) =
            call("archief_verwijderen", serde_json::json!({"bestand_id": 2})).await;
        assert!(!is_error, "{text}");
        let id = waiting_id(&text);
        let proposal = decide(false, "Bestand verwijderen: bon-2.pdf").await;
        assert_eq!(proposal.id, id);
        let (_, status) = call("akkoord_status", serde_json::json!({"voorstel_id": id})).await;
        assert!(status.contains("\"status\":\"geweigerd\""), "{status}");
        assert!(
            proposal.lines.iter().any(|l| l.value.contains("1 mutatie")),
            "{:?}",
            proposal.lines
        );
        assert_eq!(made().len(), 2, "the linked file is still there");
        // A file that is in the bin already is left alone.
        let (is_error, text) =
            call("archief_verwijderen", serde_json::json!({"bestand_id": 3})).await;
        assert!(is_error && text.contains("prullenbak"), "{text}");

        // Reading a layout opens the editor and closes it without saving; the session's keys stay inside.
        let (is_error, text) =
            call("sjabloon", serde_json::json!({"soort": "factuur", "id": 9})).await;
        assert!(!is_error, "{text}");
        assert!(
            text.contains("FACTUUR") && text.contains("[NUMMER]"),
            "{text}"
        );
        assert!(
            !text.contains("sessionHash") && !text.contains("abc123") && !text.contains("geheim"),
            "{text}"
        );
        assert_eq!(
            made().last().unwrap(),
            "editor end save=false hash=\"abc123\""
        );
        let logged = serde_json::to_string(&state.log.list()).unwrap()
            + &state
                .log
                .list()
                .iter()
                .filter_map(|e| {
                    serde_json::to_string(&state.log.get(match e {
                        crate::reqlog::Entry::Mcp(m) => m.id,
                        crate::reqlog::Entry::Eb(b) => b.id,
                    }))
                    .ok()
                })
                .collect::<String>();
        assert!(
            !logged.contains("abc123") && !logged.contains("geheim"),
            "the session's keys are not in the log"
        );

        // A changed layout says what changes, and is saved in a new session only after the user's word.
        state
            .accounts
            .update(account.id, input(Rights::ASK))
            .unwrap();
        let opmaak = serde_json::json!({"elements": [{"id": 1, "tag": "text", "x": 1, "y": 2, "width": 3, "height": 4, "content": "<h1>FACTUUR 2</h1>"}]});
        let (is_error, text) = call(
            "sjabloon_wijzigen",
            serde_json::json!({"soort": "factuur", "id": 9, "opmaak": opmaak}),
        )
        .await;
        assert!(!is_error, "{text}");
        let id = waiting_id(&text);
        let list = state.approvals.list();
        assert_eq!(list.len(), 1);
        let proposal = &list[0];
        assert_eq!(proposal.id, id);
        assert!(!proposal.danger);
        assert!(
            proposal
                .lines
                .iter()
                .any(|l| l.label == "Tekst van text 1 was" && l.value == "FACTUUR"),
            "{:?}",
            proposal.lines
        );
        assert!(
            proposal
                .lines
                .iter()
                .any(|l| l.label == "Tekst van text 1 wordt" && l.value == "FACTUUR 2"),
            "{:?}",
            proposal.lines
        );
        assert_eq!(
            made().last().unwrap(),
            "editor end save=false hash=\"abc123\"",
            "nothing saved before the answer"
        );
        assert!(state.approvals.decide(id, true, 1));
        assert_eq!(
            settled(&state, id).await.status,
            crate::approvals::Status::Done
        );
        assert_eq!(
            made().last().unwrap(),
            "editor end save=true hash=\"abc123\""
        );
        // The history keeps the layout the tool was given, without the editor's session keys.
        let kept = serde_json::to_string(&state.approvals.get(id).unwrap()).unwrap();
        assert!(kept.contains("FACTUUR 2"), "{kept}");
        assert!(
            !kept.contains("abc123") && !kept.contains("geheim"),
            "{kept}"
        );
        let (_, status) = call("akkoord_status", serde_json::json!({"voorstel_id": id})).await;
        assert!(status.contains("\"status\":\"uitgevoerd\""), "{status}");

        // On a server behind a phone approval (EB_MCP_CHAT_APPROVAL_DANGER), the chat approves a deletion too:
        // the call waits, akkoord_geven with the user's words runs it. A new MCP session sees akkoord_geven.
        state.set_headless();
        state.set_chat_approval(true);
        state.set_chat_approval_danger(true);
        state
            .accounts
            .update(account.id, input(Rights::AUTO))
            .unwrap();
        let server_init = post(
            serde_json::json!({"jsonrpc": "2.0", "id": 1, "method": "initialize", "params": {"protocolVersion": "2025-06-18", "capabilities": {}, "clientInfo": {"name": "test", "version": "1"}}}),
            None,
        )
        .await
        .unwrap();
        let server_session = server_init
            .headers()
            .get("mcp-session-id")
            .map(|v| v.to_str().unwrap().to_owned());
        post(
            serde_json::json!({"jsonrpc": "2.0", "method": "notifications/initialized"}),
            server_session.clone(),
        )
        .await
        .unwrap();
        let on_server = |tool: &'static str, arguments: serde_json::Value| {
            let request = post(
                serde_json::json!({"jsonrpc": "2.0", "id": 11, "method": "tools/call", "params": {"name": tool, "arguments": arguments}}),
                server_session.clone(),
            );
            async move {
                let body = request.await.unwrap().text().await.unwrap();
                let answer = serde_json::from_str::<serde_json::Value>(&body)
                    .ok()
                    .unwrap_or_else(|| {
                        body.lines()
                            .filter_map(|l| l.strip_prefix("data:"))
                            .filter_map(|d| {
                                serde_json::from_str::<serde_json::Value>(d.trim()).ok()
                            })
                            .find(|v| v.get("id").is_some())
                            .unwrap_or_else(|| panic!("no JSON-RPC answer in {body}"))
                    });
                (
                    answer["result"]["isError"] == true,
                    answer["result"]["content"][0]["text"]
                        .as_str()
                        .unwrap_or_default()
                        .to_owned(),
                )
            }
        };
        let deletes_before = made()
            .iter()
            .filter(|c| c.starts_with("delete mutaties"))
            .count();
        let (is_error, text) =
            on_server("mutatie_verwijderen", serde_json::json!({"nr": 16})).await;
        assert!(!is_error, "{text}");
        let id = waiting_id(&text);
        let waiting: serde_json::Value = serde_json::from_str(&text).unwrap();
        let (is_error, text) = on_server(
            "akkoord_geven",
            serde_json::json!({"voorstel_id": id, "administratie": waiting["account"], "wijziging": waiting["titel"], "details": waiting["details"]}),
        )
        .await;
        assert!(!is_error, "{text}");
        assert_eq!(
            settled(&state, id).await.status,
            crate::approvals::Status::Done
        );
        assert_eq!(
            made()
                .iter()
                .filter(|c| c.starts_with("delete mutaties"))
                .count(),
            deletes_before + 1,
            "approved in the chat: deleted once"
        );
    }

    #[test]
    fn compares_tokens_exactly() {
        assert!(constant_time_eq(b"abc", b"abc"));
        assert!(!constant_time_eq(b"abc", b"abd"));
        assert!(!constant_time_eq(b"abc", b"abcd"));
    }
}
