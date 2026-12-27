//! Admission budget shared by all accounts, credentials and listeners of one Hub.
//! Charge requests before dispatch. No waiting queue, persisted IDs or automatic replay.
use super::{ApiError, Claims};
use axum::{
    extract::{FromRequestParts, MatchedPath, RawPathParams, Request, State},
    http::{header, HeaderValue, Method, StatusCode},
    middleware::Next,
    response::{IntoResponse, Response},
};
use std::{
    collections::VecDeque,
    sync::{Arc, Mutex},
    time::{Duration, Instant},
};
use wechat_error::codes;

const WINDOW: Duration = Duration::from_secs(60);
const DEFAULT_PER_MINUTE: u64 = 10;

#[derive(Clone)]
pub(super) struct Limit {
    max: usize,
    gap: Duration,
    accepted: Arc<Mutex<VecDeque<Instant>>>,
}

fn setting(key: &str, default: u64, min: u64) -> u64 {
    let Some(raw) = std::env::var_os(key) else {
        return default;
    };
    match raw.to_str().and_then(|s| s.parse::<u64>().ok()) {
        Some(n) if (min..=60_000).contains(&n) => n,
        _ => {
            eprintln!("Invalid {key}. Expected {min}..=60000. Using {default}.");
            default
        }
    }
}

impl Limit {
    pub(super) fn from_env() -> Self {
        Self::new(
            setting(
                "AGENT_WECHAT_GLOBAL_WRITES_PER_MINUTE",
                DEFAULT_PER_MINUTE,
                1,
            ) as usize,
            Duration::from_millis(setting("AGENT_WECHAT_GLOBAL_WRITE_GAP_MS", 0, 0)),
        )
    }

    fn new(max: usize, gap: Duration) -> Self {
        Self {
            max,
            gap,
            accepted: Arc::default(),
        }
    }

    // Sample time inside the lock. Never hold it across an await or upstream I/O.
    fn take(&self, clock: impl FnOnce() -> Instant) -> Result<(), Duration> {
        let mut times = self
            .accepted
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let now = clock();
        while times
            .front()
            .is_some_and(|first| now.duration_since(*first) >= WINDOW)
        {
            times.pop_front();
        }
        let gap_wait = times.back().map_or(Duration::ZERO, |last| {
            self.gap.saturating_sub(now.duration_since(*last))
        });
        let wait = if times.len() >= self.max {
            gap_wait.max(WINDOW.saturating_sub(now.duration_since(times[0])))
        } else {
            gap_wait
        };
        if !wait.is_zero() {
            return Err(wait);
        }
        times.push_back(now);
        Ok(())
    }
}

#[derive(Debug, Copy, Clone, PartialEq, Eq)]
enum Access {
    Admin,
    Send,
    Forward,
    Retry,
    UnsafeRpc,
}

// Match registered templates after alias resolution, never user-supplied path fragments.
// Keep safety actions (including cancellation and revoke), sync, reads and uploads usable.
fn access(method: &Method, path: &str) -> Option<Access> {
    let tail = path.strip_prefix("/v1/accounts/{a}/")?;
    match (method.as_str(), tail) {
        (
            "POST",
            "sends"
            | "moments"
            | "moments/{id}/comments"
            | "custom-stickers"
            | "official-accounts/{id}/menu-clicks"
            | "messages/recall"
            | "messages/{id}/recall"
            | "jobs/{id}/retry-completed-upload"
            | "media-jobs/{id}/retry-completed-upload",
        )
        | ("PUT" | "DELETE", "sticker-packs/{id}/membership" | "moments/{id}/like")
        | ("PATCH" | "DELETE", "custom-stickers/{id}" | "moments/{id}")
        | ("DELETE", "moments/{id}/comments/{comment}") => Some(Access::Send),
        ("POST", "forwards") => Some(Access::Forward),
        ("POST", "jobs/{id}/retry" | "media-jobs/{id}/retry") => Some(Access::Retry),
        ("POST", "unsafe/rpc") => Some(Access::UnsafeRpc),
        (
            "POST",
            "contact-labels"
            | "contact-requests"
            | "contact-requests/{id}/accept"
            | "favorites"
            | "groups"
            | "groups/{id}/leave"
            | "groups/{id}/pins"
            | "groups/{room}/members"
            | "message-reminders"
            | "messages/{id}/red-packet/open"
            | "messages/{id}/transfer/accept"
            | "messages/{id}/transfer/refuse"
            | "official-accounts"
            | "profile/qr-code/reset",
        )
        | (
            "PATCH" | "DELETE",
            "contact-labels/{id}" | "contacts/{id}" | "favorite-tags/{id}" | "favorites/{id}",
        )
        | ("PATCH", "groups/{id}" | "profile")
        | (
            "PUT" | "DELETE",
            "contacts/{id}/remark-image"
            | "groups/{id}/administrators/{username}"
            | "groups/{id}/announcement"
            | "profile/status",
        )
        | (
            "PUT",
            "favorites/{id}/note"
            | "groups/{id}/join-approval"
            | "groups/{id}/my-name"
            | "official-accounts/{id}/star"
            | "profile/avatar"
            | "profile/cover"
            | "threads/{id}/fold"
            | "threads/{id}/notifications"
            | "threads/{id}/pin",
        )
        | (
            "DELETE",
            "contact-requests/{id}"
            | "groups/{id}/pins/{pin}"
            | "groups/{room}/members"
            | "message-reminders/{id}"
            | "official-accounts/{id}",
        ) => Some(Access::Admin),
        _ => None,
    }
}

impl Access {
    // Check the route's base permission before charging. Handlers still validate
    // payload-dependent scopes, job ownership and the unsafe-protocol configuration.
    fn allowed(self, claims: &Claims, account: &str, core: &super::Core) -> bool {
        let has = |scope| claims.require(Some(account), scope).is_ok();
        match self {
            Self::Admin => has("admin"),
            Self::Send => has("send"),
            Self::Forward => has("read") && has("send"),
            Self::Retry => has("send") || has("media"),
            Self::UnsafeRpc => claims
                .require_unsafe(
                    account,
                    "unsafe-rpc",
                    core.allows_unsafe_protocol(),
                    codes::UNSAFE_RPC_SCOPE_REQUIRED,
                )
                .is_ok(),
        }
    }
}

fn limited(wait: Duration) -> Response {
    let seconds = wait.as_secs() + u64::from(wait.subsec_nanos() != 0);
    let mut response = ApiError::new(
        StatusCode::TOO_MANY_REQUESTS,
        codes::GLOBAL_WRITE_RATE_LIMITED.as_str(),
    )
    .into_response();
    response
        .headers_mut()
        .insert(header::RETRY_AFTER, HeaderValue::from(seconds));
    response
        .headers_mut()
        .insert(header::CACHE_CONTROL, HeaderValue::from_static("no-store"));
    response
}

pub(super) async fn admit(
    State((limit, core)): State<(Limit, Arc<super::Core>)>,
    request: Request,
    next: Next,
) -> Response {
    let kind = request
        .extensions()
        .get::<MatchedPath>()
        .and_then(|path| access(request.method(), path.as_str()));
    let Some(kind) = kind else {
        return next.run(request).await;
    };
    let (mut parts, body) = request.into_parts();
    let params = match RawPathParams::from_request_parts(&mut parts, &()).await {
        Ok(params) => params,
        Err(error) => return error.into_response(),
    };
    let allowed = params
        .iter()
        .find(|(name, _)| *name == "a")
        .zip(parts.extensions.get::<Claims>())
        .is_some_and(|((_, account), claims)| kind.allowed(claims, account, &core));
    if allowed {
        if let Err(wait) = limit.take(Instant::now) {
            return limited(wait);
        }
    }
    next.run(Request::from_parts(parts, body)).await
}

/// Keep large input-validation matrices independent of the operator's settings.
/// These fixtures still use the same router and admission path.
#[cfg(test)]
pub(crate) fn validation_router(core: Arc<super::Core>, token: &str) -> axum::Router {
    super::router_with_limit(core, token, Limit::new(1_000, Duration::ZERO))
}

#[cfg(test)]
mod tests;
