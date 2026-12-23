//! Loopback JSON for non-browser clients. The caller never supplies a host path.
use super::{Reply, Review, Shared};
use anyhow::{Result, ensure};
use axum::{
    Json, Router,
    extract::{DefaultBodyLimit, Query, Request, State},
    http::{HeaderValue, Method, StatusCode, header},
    middleware::{self, Next},
    response::{IntoResponse, Response},
    routing::{get, post},
};
use serde_json::json;
use std::{net::Ipv4Addr, sync::Arc, time::Duration};
use subtle::ConstantTimeEq;
use tokio::{net::TcpListener, sync::Semaphore, time::timeout};

fn reply(result: Reply) -> Response {
    match result {
        Ok(value) => Json(value).into_response(),
        Err(reason) => (StatusCode::CONFLICT, Json(json!({"error":reason}))).into_response(),
    }
}

struct Guard {
    key: String,
    slots: Semaphore,
}

async fn guard(State(auth): State<Arc<Guard>>, req: Request, next: Next) -> Response {
    let mut values = req.headers().get_all(header::AUTHORIZATION).iter();
    let token = values
        .next()
        .and_then(|v| v.as_bytes().strip_prefix(b"Bearer "));
    if values.next().is_some() || !token.is_some_and(|v| bool::from(v.ct_eq(auth.key.as_bytes()))) {
        return StatusCode::UNAUTHORIZED.into_response();
    }
    if req.headers().contains_key(header::ORIGIN)
        || !matches!(*req.method(), Method::GET | Method::POST)
        || (req.uri().query().is_some() && req.uri().path() != "/v1/review")
    {
        return StatusCode::BAD_REQUEST.into_response();
    }
    let Ok(_permit) = auth.slots.try_acquire() else {
        return StatusCode::TOO_MANY_REQUESTS.into_response();
    };
    let Ok(mut response) = timeout(Duration::from_secs(10), next.run(req)).await else {
        return StatusCode::REQUEST_TIMEOUT.into_response();
    };
    response
        .headers_mut()
        .insert(header::CACHE_CONTROL, HeaderValue::from_static("no-store"));
    response
}

async fn start(
    State(session): State<Shared>,
    body: Result<Json<serde_json::Value>, axum::extract::rejection::JsonRejection>,
) -> Response {
    if !matches!(body, Ok(Json(serde_json::Value::Object(map))) if map.is_empty()) {
        return StatusCode::BAD_REQUEST.into_response();
    }
    reply(session.start().await)
}

async fn review(
    State(session): State<Shared>,
    query: Result<Query<Review>, axum::extract::rejection::QueryRejection>,
) -> Response {
    let Ok(Query(args)) = query else {
        return StatusCode::BAD_REQUEST.into_response();
    };
    reply(session.review(args).await)
}

pub(super) async fn serve(session: Shared, port: u16, key: String) -> Result<()> {
    ensure!(
        (32..=512).contains(&key.len())
            && key
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || b"-._~+/=".contains(&b)),
        "HK_CLIENT_KEY needs 32 to 512 ASCII bearer-token characters"
    );
    let mut app = Router::new();
    if session.preview.is_some() {
        app = app.route(
            "/v1/preview",
            get(|State(s): State<Shared>| async move { reply(s.preview()) }),
        );
    }
    if session.can_start {
        app = app.route("/v1/start", post(start));
    }
    if session.dir.is_some() {
        app = app
            .route(
                "/v1/status",
                get(|State(s): State<Shared>| async move { reply(s.status().await) }),
            )
            .route("/v1/review", get(review));
    }
    let auth = Arc::new(Guard {
        key,
        slots: Semaphore::new(4),
    });
    let cancel = session.cancel.clone();
    let app = app
        .layer(DefaultBodyLimit::max(1024))
        .layer(middleware::from_fn_with_state(auth, guard))
        .with_state(session);
    let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, port)).await?;
    eprintln!("HK listening on http://{}/v1", listener.local_addr()?);
    axum::serve(listener, app)
        .with_graceful_shutdown(cancel.cancelled_owned())
        .await?;
    Ok(())
}
