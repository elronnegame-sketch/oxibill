//! Consoles des services (agent services) :
//! - `GET /client/services/{id}/console`       page plein écran (noVNC, xterm.js ou lien externe) ;
//! - `GET /client/services/{id}/console/info`  JSON : type de console + URL du relais (+ mot de passe VNC) ;
//! - `GET /client/services/{id}/console/ws`    relais WebSocket navigateur <-> panel/hyperviseur.
//!
//! Les jetons du panel ne quittent jamais le serveur : `console/info` appelle `module.console()`,
//! garde le résultat dans un ticket à usage unique (60 s) et ne renvoie au navigateur que l'URL du
//! relais (`?t=<ticket>`) et, pour VNC, le mot de passe VNC (nécessaire à noVNC).
//! Le ticket garantit aussi que le mot de passe VNC correspond à la session ouverte par le relais
//! (Proxmox : le ticket vncproxy sert à la fois de mot de passe et d'autorisation du websocket).
use std::collections::HashMap;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use axum::extract::ws::{self, WebSocket, WebSocketUpgrade};
use axum::extract::{Path, Query, State};
use axum::http::{header, HeaderMap, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::routing::get;
use axum::{Json, Router};
use futures_util::{SinkExt, StreamExt};
use once_cell::sync::Lazy;
use serde::Deserialize;
use serde_json::{json, Value};
use tokio_tungstenite::tungstenite::{self as tg, client::IntoClientRequest};

use crate::auth::AuthUser;
use crate::client::services::{is_actionable, load_service, module_for, remote_err, JResult, JsonErr};
use crate::error::{AppError, AppResult};
use crate::modules::{ConsoleInfo, Provisioner};
use crate::models::Service;
use crate::provisioning;
use crate::state::AppState;
use crate::theme;

pub fn router() -> Router<AppState> {
    Router::new()
        .route("/client/services/{id}/console", get(page))
        .route("/client/services/{id}/console/info", get(info))
        .route("/client/services/{id}/console/ws", get(ws_handler))
}

/// Inactivité maximale (aucun message du navigateur) avant fermeture du relais.
const IDLE_TIMEOUT: Duration = Duration::from_secs(30 * 60);
const TICKET_TTL: Duration = Duration::from_secs(60);

struct Ticket {
    service_id: i64,
    user_id: i64,
    info: ConsoleInfo,
    created: Instant,
}

static TICKETS: Lazy<Mutex<HashMap<String, Ticket>>> = Lazy::new(Default::default);

fn issue_ticket(service_id: i64, user_id: i64, info: ConsoleInfo) -> String {
    let token = crate::auth::random_token(40);
    let mut map = TICKETS.lock().expect("verrou");
    map.retain(|_, t| t.created.elapsed() < TICKET_TTL);
    map.insert(token.clone(), Ticket { service_id, user_id, info, created: Instant::now() });
    token
}

fn take_ticket(token: &str, service_id: i64, user_id: i64) -> Option<ConsoleInfo> {
    let mut map = TICKETS.lock().expect("verrou");
    let t = map.remove(token)?;
    (t.service_id == service_id && t.user_id == user_id && t.created.elapsed() < TICKET_TTL).then_some(t.info)
}

fn console_kind(info: &ConsoleInfo) -> &'static str {
    match info {
        ConsoleInfo::Vnc { .. } => "vnc",
        ConsoleInfo::Terminal { .. } => "terminal",
        ConsoleInfo::External { .. } => "external",
    }
}

// ---------------------------------------------------------------------------
// Page
// ---------------------------------------------------------------------------

async fn page(State(state): State<AppState>, AuthUser(user, ctx): AuthUser, Path(id): Path<i64>) -> AppResult<Response> {
    let svc = load_service(&state, &user, id).await?;
    if !is_actionable(&svc) {
        return Err(AppError::bad("Ce service n'est pas actif : la console est indisponible."));
    }
    let (_, m) = module_for(&state, &svc).await?.ok_or_else(|| AppError::bad("Ce service n'est rattaché à aucun serveur."))?;
    let caps = m.capabilities();
    if caps.console.is_empty() {
        return Err(AppError::bad("Aucune console n'est disponible pour ce service."));
    }
    let mut c = tera::Context::new();
    c.insert("service", &svc);
    c.insert("caps", &caps);
    c.insert("console_kind", caps.console);
    theme::render(&state, &ctx, "client/service/console.html", c).await
}

// ---------------------------------------------------------------------------
// Infos (JSON)
// ---------------------------------------------------------------------------

async fn info(State(state): State<AppState>, AuthUser(user, ctx): AuthUser, Path(id): Path<i64>) -> JResult {
    let svc = load_service(&state, &user, id).await?;
    if !is_actionable(&svc) {
        return Err(JsonErr(StatusCode::CONFLICT, "Ce service n'est pas actif : la console est indisponible.".into()));
    }
    let (_, m) = module_for(&state, &svc).await?.ok_or_else(|| JsonErr::bad("Ce service n'est rattaché à aucun serveur."))?;
    if m.capabilities().console.is_empty() {
        return Err(JsonErr::bad("Aucune console n'est disponible pour ce service."));
    }
    let info = m.console(&svc).await.map_err(|e| JsonErr(StatusCode::BAD_GATEWAY, remote_err(id, &e, user.is_admin())))?;
    provisioning::event(&state, id, Some(user.id), "console.open", "Ouverture de la console").await;
    ctx.log(&state, "service.console", json!({"service_id": id})).await;
    let kind = console_kind(&info);
    let out = match &info {
        ConsoleInfo::External { url } => json!({ "type": kind, "url": url }),
        ConsoleInfo::Vnc { password, .. } => {
            let password = password.clone();
            let t = issue_ticket(id, user.id, info);
            json!({ "type": kind, "ws": format!("/client/services/{id}/console/ws?t={t}"), "password": password })
        }
        ConsoleInfo::Terminal { .. } => {
            let t = issue_ticket(id, user.id, info);
            json!({ "type": kind, "ws": format!("/client/services/{id}/console/ws?t={t}") })
        }
    };
    Ok(Json(out))
}

// ---------------------------------------------------------------------------
// Relais WebSocket
// ---------------------------------------------------------------------------

#[derive(Deserialize)]
struct WsQuery {
    #[serde(default)]
    t: String,
}

/// Refuse les connexions WebSocket initiées depuis un autre site (CSWSH).
fn same_origin(headers: &HeaderMap) -> bool {
    let Some(origin) = headers.get(header::ORIGIN).and_then(|v| v.to_str().ok()) else { return true };
    let host = headers
        .get("x-forwarded-host")
        .or_else(|| headers.get(header::HOST))
        .and_then(|v| v.to_str().ok())
        .unwrap_or("");
    let o_host = origin.split("://").nth(1).unwrap_or("").trim_end_matches('/');
    !host.is_empty() && o_host.eq_ignore_ascii_case(host)
}

async fn ws_handler(
    State(state): State<AppState>,
    AuthUser(user, _ctx): AuthUser,
    Path(id): Path<i64>,
    Query(q): Query<WsQuery>,
    headers: HeaderMap,
    upgrade: WebSocketUpgrade,
) -> AppResult<Response> {
    if !same_origin(&headers) {
        return Err(AppError::Forbidden);
    }
    let svc = load_service(&state, &user, id).await?;
    if !is_actionable(&svc) {
        return Err(AppError::bad("Ce service n'est pas actif."));
    }
    let module = module_for(&state, &svc).await?.map(|(_, m)| m);
    // Erreurs « métier » : on accepte la connexion puis on la ferme avec une raison lisible
    // (un refus HTTP n'est pas visible côté navigateur pour un WebSocket).
    let checked: Result<(Box<dyn Provisioner>, ConsoleInfo), &'static str> = match (module, take_ticket(&q.t, id, user.id)) {
        (None, _) => Err("Ce service n'est rattaché à aucun serveur."),
        (_, None) => Err("Session de console expirée, rechargez la page."),
        (Some(_), Some(ConsoleInfo::External { .. })) => Err("Console externe : elle s'ouvre dans le panel, pas via le relais."),
        (Some(m), Some(info)) => Ok((m, info)),
    };
    let admin = user.is_admin();
    Ok(upgrade
        .protocols(["binary"])
        .max_message_size(64 << 20)
        .on_upgrade(move |mut socket| async move {
            match checked {
                Ok((module, info)) => relay(socket, svc, Arc::from(module), info, admin).await,
                Err(reason) => {
                    let _ = socket.send(ws::Message::Close(Some(ws::CloseFrame { code: 1008, reason: reason.into() }))).await;
                }
            }
        })
        .into_response())
}

/// Vérificateur TLS qui accepte tout certificat (serveurs `verify_tls = false`, certificats auto-signés).
#[derive(Debug)]
struct AcceptAnyCert(Arc<rustls::crypto::CryptoProvider>);

impl rustls::client::danger::ServerCertVerifier for AcceptAnyCert {
    fn verify_server_cert(
        &self,
        _end_entity: &rustls::pki_types::CertificateDer<'_>,
        _intermediates: &[rustls::pki_types::CertificateDer<'_>],
        _server_name: &rustls::pki_types::ServerName<'_>,
        _ocsp_response: &[u8],
        _now: rustls::pki_types::UnixTime,
    ) -> Result<rustls::client::danger::ServerCertVerified, rustls::Error> {
        Ok(rustls::client::danger::ServerCertVerified::assertion())
    }

    fn verify_tls12_signature(
        &self,
        message: &[u8],
        cert: &rustls::pki_types::CertificateDer<'_>,
        dss: &rustls::DigitallySignedStruct,
    ) -> Result<rustls::client::danger::HandshakeSignatureValid, rustls::Error> {
        rustls::crypto::verify_tls12_signature(message, cert, dss, &self.0.signature_verification_algorithms)
    }

    fn verify_tls13_signature(
        &self,
        message: &[u8],
        cert: &rustls::pki_types::CertificateDer<'_>,
        dss: &rustls::DigitallySignedStruct,
    ) -> Result<rustls::client::danger::HandshakeSignatureValid, rustls::Error> {
        rustls::crypto::verify_tls13_signature(message, cert, dss, &self.0.signature_verification_algorithms)
    }

    fn supported_verify_schemes(&self) -> Vec<rustls::SignatureScheme> {
        self.0.signature_verification_algorithms.supported_schemes()
    }
}

fn insecure_connector() -> anyhow::Result<tokio_tungstenite::Connector> {
    let provider = Arc::new(rustls::crypto::ring::default_provider());
    let cfg = rustls::ClientConfig::builder_with_provider(provider.clone())
        .with_safe_default_protocol_versions()?
        .dangerous()
        .with_custom_certificate_verifier(Arc::new(AcceptAnyCert(provider)))
        .with_no_client_auth();
    Ok(tokio_tungstenite::Connector::Rustls(Arc::new(cfg)))
}

type Upstream = tokio_tungstenite::WebSocketStream<tokio_tungstenite::MaybeTlsStream<tokio::net::TcpStream>>;

async fn connect_upstream(ws_url: &str, headers: &[(String, String)], verify_tls: bool, binary_proto: bool) -> anyhow::Result<Upstream> {
    let mut req = ws_url.into_client_request()?;
    for (k, v) in headers {
        let name = http::HeaderName::from_bytes(k.as_bytes())?;
        req.headers_mut().insert(name, http::HeaderValue::from_str(v)?);
    }
    if binary_proto && !req.headers().contains_key(http::header::SEC_WEBSOCKET_PROTOCOL) {
        req.headers_mut().insert(http::header::SEC_WEBSOCKET_PROTOCOL, http::HeaderValue::from_static("binary"));
    }
    let connector = if verify_tls { None } else { Some(insecure_connector()?) };
    let cfg = tg::protocol::WebSocketConfig::default().max_message_size(Some(64 << 20));
    let (ws, _resp) = tokio::time::timeout(
        Duration::from_secs(20),
        tokio_tungstenite::connect_async_tls_with_config(req, Some(cfg), false, connector),
    )
    .await
    .map_err(|_| anyhow::anyhow!("délai de connexion dépassé"))??;
    Ok(ws)
}

/// Message d'erreur envoyé au navigateur avant fermeture.
async fn send_error(socket: &mut WebSocket, terminal: bool, msg: &str) {
    if terminal {
        let payload = json!({ "event": "daemon error", "args": [msg] }).to_string();
        let _ = socket.send(ws::Message::Text(payload.into())).await;
    }
    let _ = socket
        .send(ws::Message::Close(Some(ws::CloseFrame { code: 1011, reason: truncate_bytes(msg, 120).into() })))
        .await;
}

/// Tronque à `max` octets sur une frontière de caractère (raison de fermeture ≤ 123 octets).
fn truncate_bytes(s: &str, max: usize) -> String {
    let mut out = String::new();
    for c in s.chars() {
        if out.len() + c.len_utf8() > max {
            break;
        }
        out.push(c);
    }
    out
}

fn to_upstream(m: ws::Message) -> Option<tg::Message> {
    Some(match m {
        ws::Message::Text(t) => tg::Message::text(t.as_str()),
        ws::Message::Binary(b) => tg::Message::Binary(b),
        ws::Message::Ping(b) => tg::Message::Ping(b),
        ws::Message::Pong(b) => tg::Message::Pong(b),
        ws::Message::Close(c) => tg::Message::Close(c.map(|c| tg::protocol::CloseFrame {
            code: sanitize_close(c.code).into(),
            reason: c.reason.as_str().to_string().into(),
        })),
    })
}

fn to_client(m: tg::Message) -> Option<ws::Message> {
    Some(match m {
        tg::Message::Text(t) => ws::Message::Text(t.as_str().to_string().into()),
        tg::Message::Binary(b) => ws::Message::Binary(b),
        tg::Message::Ping(b) => ws::Message::Ping(b),
        tg::Message::Pong(b) => ws::Message::Pong(b),
        tg::Message::Close(c) => ws::Message::Close(c.map(|c| ws::CloseFrame {
            code: sanitize_close(c.code.into()),
            reason: c.reason.as_str().to_string().into(),
        })),
        tg::Message::Frame(_) => return None,
    })
}

/// Codes de fermeture qu'un pair n'a pas le droit d'envoyer (1005/1006/1015) → 1000.
fn sanitize_close(code: u16) -> u16 {
    match code {
        1005 | 1006 | 1015 => 1000,
        c => c,
    }
}

/// Évènement Wings d'un message texte (`{"event": "...", "args": [...]}`).
fn wings_event(text: &str) -> Option<String> {
    if !text.starts_with('{') {
        return None;
    }
    serde_json::from_str::<Value>(text).ok()?.get("event")?.as_str().map(String::from)
}

async fn relay(mut client: WebSocket, svc: Service, module: Arc<dyn Provisioner>, info: ConsoleInfo, admin: bool) {
    let (ws_url, headers, verify_tls, auth_message, terminal) = match info {
        ConsoleInfo::Vnc { ws_url, headers, verify_tls, .. } => (ws_url, headers, verify_tls, None, false),
        ConsoleInfo::Terminal { ws_url, headers, auth_message, verify_tls } => (ws_url, headers, verify_tls, auth_message, true),
        ConsoleInfo::External { .. } => return,
    };
    let id = svc.id;

    let upstream = match connect_upstream(&ws_url, &headers, verify_tls, !terminal).await {
        Ok(u) => Ok(u),
        // Certains websockify ne négocient pas de sous-protocole : on réessaie sans.
        Err(e) if !terminal && headers.iter().all(|(k, _)| !k.eq_ignore_ascii_case("sec-websocket-protocol")) => {
            tracing::debug!("console {id}: nouvel essai sans sous-protocole ({e:#})");
            connect_upstream(&ws_url, &headers, verify_tls, false).await
        }
        Err(e) => Err(e),
    };
    let upstream = match upstream {
        Ok(u) => u,
        Err(e) => {
            let msg = remote_err(id, &e.context("connexion à la console distante"), admin);
            send_error(&mut client, terminal, &msg).await;
            return;
        }
    };
    tracing::info!("console {id}: relais ouvert ({})", if terminal { "terminal" } else { "vnc" });
    let (mut up_tx, mut up_rx) = upstream.split();
    let (mut cl_tx, mut cl_rx) = client.split();

    if let Some(auth) = auth_message {
        if up_tx.send(tg::Message::text(auth)).await.is_err() {
            let _ = cl_tx.send(ws::Message::Close(None)).await;
            return;
        }
    }

    let idle = tokio::time::sleep(IDLE_TIMEOUT);
    tokio::pin!(idle);
    let mut last_refresh: Option<Instant> = None;

    loop {
        tokio::select! {
            msg = cl_rx.next() => {
                let Some(Ok(msg)) = msg else {
                    let _ = up_tx.send(tg::Message::Close(None)).await;
                    break;
                };
                let closing = matches!(msg, ws::Message::Close(_));
                if !matches!(msg, ws::Message::Pong(_)) {
                    idle.as_mut().reset(tokio::time::Instant::now() + IDLE_TIMEOUT);
                }
                // Le navigateur ne doit jamais pouvoir s'authentifier lui-même auprès du daemon.
                if terminal {
                    if let ws::Message::Text(t) = &msg {
                        if wings_event(t.as_str()).as_deref() == Some("auth") {
                            continue;
                        }
                    }
                }
                if let Some(m) = to_upstream(msg) {
                    if up_tx.send(m).await.is_err() {
                        break;
                    }
                }
                if closing {
                    break;
                }
            }
            msg = up_rx.next() => {
                let msg = match msg {
                    Some(Ok(m)) => m,
                    Some(Err(e)) => {
                        tracing::debug!("console {id}: flux distant interrompu: {e}");
                        let _ = cl_tx.send(ws::Message::Close(Some(ws::CloseFrame { code: 1011, reason: "Console distante interrompue".into() }))).await;
                        break;
                    }
                    None => {
                        let _ = cl_tx.send(ws::Message::Close(None)).await;
                        break;
                    }
                };
                if terminal {
                    if let tg::Message::Text(t) = &msg {
                        match wings_event(t.as_str()).as_deref() {
                            Some("token expiring") | Some("token expired") => {
                                // Rafraîchit le jeton (au plus une fois toutes les 10 s).
                                if last_refresh.map(|t| t.elapsed() > Duration::from_secs(10)).unwrap_or(true) {
                                    last_refresh = Some(Instant::now());
                                    match module.console(&svc).await {
                                        Ok(ConsoleInfo::Terminal { auth_message: Some(a), .. }) => {
                                            if up_tx.send(tg::Message::text(a)).await.is_err() {
                                                break;
                                            }
                                        }
                                        Ok(_) => tracing::warn!("console {id}: renouvellement du jeton sans message d'authentification"),
                                        Err(e) => tracing::warn!("console {id}: renouvellement du jeton impossible: {e:#}"),
                                    }
                                }
                                continue;
                            }
                            _ => {}
                        }
                    }
                }
                let closing = matches!(msg, tg::Message::Close(_));
                if let Some(m) = to_client(msg) {
                    if cl_tx.send(m).await.is_err() {
                        let _ = up_tx.send(tg::Message::Close(None)).await;
                        break;
                    }
                }
                if closing {
                    break;
                }
            }
            _ = &mut idle => {
                tracing::info!("console {id}: fermeture pour inactivité");
                if terminal {
                    let payload = json!({ "event": "daemon message", "args": ["Session fermée après 30 minutes d'inactivité."] }).to_string();
                    let _ = cl_tx.send(ws::Message::Text(payload.into())).await;
                }
                let _ = cl_tx.send(ws::Message::Close(Some(ws::CloseFrame { code: 1000, reason: "Inactivité".into() }))).await;
                let _ = up_tx.send(tg::Message::Close(None)).await;
                break;
            }
        }
    }
    let _ = up_tx.close().await;
    let _ = cl_tx.close().await;
    tracing::info!("console {id}: relais fermé");
}
