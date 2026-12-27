use super::*;
use crate::{
    http_route_table::all_routes,
    http_route_types::Scope,
    router_with_limit,
    tests::{setup, OWNER},
};
use axum::{body::Body, Router};
use http_body_util::BodyExt;
use sha2::{Digest, Sha256};
use tower::ServiceExt;

#[test]
fn rolling_window_and_gap_use_the_later_deadline() {
    let start = Instant::now();
    let limit = Limit::new(2, Duration::from_secs(3));
    let at = |s| limit.take(|| start + Duration::from_secs(s));
    assert_eq!(at(0), Ok(()));
    assert_eq!(at(1), Err(Duration::from_secs(2)));
    assert_eq!(at(3), Ok(()));
    assert_eq!(at(4), Err(Duration::from_secs(56)));
    assert_eq!(at(59), Err(Duration::from_secs(1)));
    assert_eq!(at(60), Ok(()));
    assert_eq!(at(62), Err(Duration::from_secs(1)));
    assert_eq!(at(63), Ok(()));
    assert_eq!(at(600), Ok(()));
    assert_eq!(
        limited(Duration::from_millis(1001)).headers()["retry-after"],
        "2"
    );
    assert_eq!(
        limited(Duration::from_nanos(1)).headers()["retry-after"],
        "1"
    );
}

#[test]
fn simultaneous_callers_cannot_oversubscribe() {
    let limit = Limit::new(4, Duration::ZERO);
    let at = Instant::now();
    let workers = (0..32)
        .map(|_| {
            let shared = limit.clone();
            std::thread::spawn(move || shared.take(|| at).is_ok())
        })
        .collect::<Vec<_>>();
    let count = workers
        .into_iter()
        .map(|w| w.join().unwrap())
        .filter(|&ok| ok)
        .count();
    assert_eq!(count, 4);
    assert_eq!(limit.take(|| at + WINDOW), Ok(()));
}

#[test]
fn declared_mutations_have_a_policy_and_correct_base_scope() {
    for route in all_routes() {
        let Some(tail) = route.path.strip_prefix("/v1/accounts/{a}/") else {
            continue;
        };
        let method: Method = route.method.parse().unwrap();
        let actual = access(&method, route.path);
        let expected = if method == Method::GET
            || matches!(
                tail,
                "projection/recover"
                    | "sends/{id}/cancel"
                    | "threads/{id}/typing"
                    | "uploads"
                    | "uploads/{id}"
                    | "sticker-preparations"
                    | "sticker-syncs"
            ) {
            None
        } else {
            match route.scope {
                Scope::One("send") => Some(Access::Send),
                Scope::One("admin") => Some(Access::Admin),
                Scope::Unsafe("unsafe-rpc") => Some(Access::UnsafeRpc),
                Scope::Depends { .. } if tail == "forwards" => Some(Access::Forward),
                Scope::Depends { .. } if tail == "sends" => Some(Access::Send),
                Scope::Depends { .. } if tail.ends_with("/retry") => Some(Access::Retry),
                _ => None,
            }
        };
        assert_eq!(actual, expected, "{} {}", route.method, route.path);
    }
}

async fn request(app: &Router, method: &str, path: &str, token: &str) -> Response {
    let req = Request::builder()
        .method(method)
        .uri(path)
        .header("authorization", format!("Bearer {token}"))
        .header("content-type", "application/json")
        .body(Body::from(r#"{"name":"test"}"#))
        .unwrap();
    app.clone().oneshot(req).await.unwrap()
}

#[tokio::test]
async fn disabled_rpc_neither_spends_quota_nor_hides_the_permission_error() {
    let (_temp, core, _) = setup();
    let token = "cccccccccccccccccccccccccccccccc";
    core.store
        .issue_token(
            "rpc-only",
            &format!("{:x}", Sha256::digest(token.as_bytes())),
            &["one".into()],
            &["unsafe-rpc".into()],
            None,
        )
        .unwrap();
    let limit = Limit::new(1, Duration::ZERO);
    let app = router_with_limit(core.clone(), OWNER, limit.clone());
    let path = "/v1/accounts/one/unsafe/rpc";
    let status = async || request(&app, "POST", path, token).await.status();
    assert_eq!(status().await, StatusCode::FORBIDDEN);
    assert_eq!(limit.take(Instant::now), Ok(()));
    assert_eq!(status().await, StatusCode::FORBIDDEN);
    core.configure_allow_unsafe_protocol(true);
    assert_eq!(status().await, StatusCode::TOO_MANY_REQUESTS);
}

#[tokio::test]
async fn one_budget_across_tokens_accounts_and_methods_before_dispatch() {
    let (_temp, core, _) = setup();
    let token = "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb";
    core.store.set_account_alias("two", "alias-two").unwrap();
    core.store
        .issue_token(
            "send-only",
            &format!("{:x}", Sha256::digest(token.as_bytes())),
            &["two".into()],
            &["send".into()],
            None,
        )
        .unwrap();
    let limit = Limit::new(1, Duration::ZERO);
    let app = router_with_limit(core, OWNER, limit.clone());
    for (key, path, expected) in [
        ("bad", "/v1/accounts/one/sends", StatusCode::UNAUTHORIZED),
        (token, "/v1/accounts/one/sends", StatusCode::FORBIDDEN),
        (
            token,
            "/v1/accounts/two/contact-labels",
            StatusCode::FORBIDDEN,
        ),
    ] {
        assert_eq!(request(&app, "POST", path, key).await.status(), expected);
    }
    assert!(limit.accepted.lock().unwrap().is_empty());
    // This invalid body cannot reach WeChat. It still uses a request slot.
    let first = request(&app, "POST", "/v1/accounts/alias-two/sends", token).await;
    assert_eq!(first.status(), StatusCode::BAD_REQUEST);
    for (verb, path) in [
        ("POST", "/v1/accounts/one/moments"),
        ("PATCH", "/v1/accounts/one/contact-labels/42?x=1"),
        ("PATCH", "/v1/accounts/one/contacts/sample"),
        ("POST", "/v1/accounts/one/contact-requests/123/accept"),
        ("POST", "/v1/accounts/two/sends"),
        ("POST", "/v1/accounts/two/jobs/123/retry"),
    ] {
        let res = request(&app, verb, path, OWNER).await;
        assert_eq!(res.status(), StatusCode::TOO_MANY_REQUESTS, "{path}");
        let wait = res.headers()["retry-after"]
            .to_str()
            .unwrap()
            .parse::<u64>()
            .unwrap();
        assert!((1..=60).contains(&wait));
        let bytes = res.into_body().collect().await.unwrap().to_bytes();
        let body: serde_json::Value = serde_json::from_slice(&bytes).unwrap();
        assert_eq!(body["error"]["code"], "global_write_rate_limited");
    }
    for (verb, path) in [
        ("GET", "/health"),
        ("GET", "/v1/status"),
        ("GET", "/v1/accounts"),
        ("POST", "/v1/accounts/one/contact-labels/refresh"),
        ("POST", "/v1/accounts/one/sends/123/cancel"),
        ("POST", "/v1/accounts/one/auth/disconnect"),
        ("POST", "/v1/accounts/one/auth/logout-local"),
    ] {
        assert_ne!(
            request(&app, verb, path, OWNER).await.status(),
            StatusCode::TOO_MANY_REQUESTS,
            "{path}"
        );
    }
}
