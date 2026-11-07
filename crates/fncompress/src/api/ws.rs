use std::time::Duration;

use axum::{
    extract::{
        ws::{Message, WebSocket},
        State, WebSocketUpgrade,
    },
    response::Response,
};
use tokio::{sync::broadcast::error::RecvError, time::Instant};
use utoipa_axum::{router::OpenApiRouter, routes};

use super::ApiState;

/// Idle time before a `ping`, as on `/api/events`.
const PING: Duration = Duration::from_secs(5);

pub fn routes() -> OpenApiRouter<ApiState> {
    OpenApiRouter::new().routes(routes!(ws))
}

/// The events of `/api/events` over a WebSocket: each text message is one
/// event's JSON, named by its `event` field, plus `{"event":"ready"}` first,
/// `{"event":"lagged","missed":n}` and `{"event":"ping"}` (every 5 s while
/// nothing else is sent). The client sends nothing.
///
/// A reverse proxy that holds an HTTP response back until it ends (seen: the
/// router in front of a domain name, ADR 0012) cannot do that to a WebSocket,
/// so this is the stream the front end tries first.
#[utoipa::path(get, path = "/api/ws", tag = "tasks",
    responses((status = 101, description = "WebSocket 事件流")))]
async fn ws(State(state): State<ApiState>, upgrade: WebSocketUpgrade) -> Response {
    upgrade.on_upgrade(move |socket| stream(socket, state))
}

async fn stream(mut socket: WebSocket, state: ApiState) {
    let mut rx = state.app.events.subscribe();
    let mut shutdown = state.shutdown.clone();
    let stop = async move {
        let _ = shutdown.wait_for(|stopping| *stopping).await;
    };
    tokio::pin!(stop);
    let mut text = String::from(r#"{"event":"ready"}"#);
    let ping = tokio::time::sleep(PING);
    tokio::pin!(ping);
    loop {
        if socket.send(Message::Text(text.into())).await.is_err() {
            return;
        }
        ping.as_mut().reset(Instant::now() + PING);
        text = loop {
            tokio::select! {
                r = rx.recv() => break match r {
                    Ok(e) => serde_json::to_string(&e).expect("serializable"),
                    Err(RecvError::Lagged(n)) => format!(r#"{{"event":"lagged","missed":{n}}}"#),
                    Err(RecvError::Closed) => return,
                },
                _ = &mut ping => break r#"{"event":"ping"}"#.into(),
                // Pings from the client are answered by the library.
                m = socket.recv() => match m {
                    Some(Ok(Message::Close(_)) | Err(_)) | None => return,
                    Some(Ok(_)) => {}
                },
                _ = &mut stop => {
                    let _ = socket.send(Message::Close(None)).await;
                    return;
                }
            }
        };
    }
}
