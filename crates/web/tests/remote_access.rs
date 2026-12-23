//! The public side: nothing without a login, limited guesses, exact Host and Origin, base path.

use std::path::Path;
use std::sync::Arc;

use axum::body::Body;
use axum::http::header::{
    CACHE_CONTROL, CONTENT_TYPE, COOKIE, HOST, LOCATION, ORIGIN, RETRY_AFTER, SET_COOKIE,
};
use axum::http::{HeaderMap, Method, Request, StatusCode};
use axum::Router;
use http_body_util::BodyExt;
use kicklarkcia_core::{ApiKeySource, CoreConfig, CoreService};
use kicklarkcia_web::api::ToolsStatus;
use kicklarkcia_web::remote::{build_public_router, LoginError, RemoteAccess, RemoteConfig};
use kicklarkcia_web::{build_router, AppState};
use tempfile::TempDir;
use tower::ServiceExt;

const PUBLIC_HOST: &str = "ornek.com";
const PUBLIC_ORIGIN: &str = "https://ornek.com";
const PASSWORD: &str = "deneme sifresi 1";
const LOCAL_PORT: u16 = 4949;

struct Site {
    dir: TempDir,
    state: AppState,
    public: Router,
    local: Router,
}

fn site() -> Site {
    let dir = TempDir::new().unwrap();
    let core = Arc::new(CoreService::new(CoreConfig::new(dir.path())).unwrap());
    let state = AppState::new(
        core,
        LOCAL_PORT,
        ApiKeySource::Missing,
        ToolsStatus::all_present(),
    );
    let config = RemoteConfig::new("https://ornek.com/larkcia", 4952).unwrap();
    Site {
        dir,
        public: build_public_router(state.clone(), config),
        local: build_router(state.clone()),
        state,
    }
}

struct Reply {
    status: StatusCode,
    headers: HeaderMap,
    body: String,
}

async fn send(router: &Router, req: Request<Body>) -> Reply {
    let resp = router.clone().oneshot(req).await.unwrap();
    let (parts, body) = resp.into_parts();
    let bytes = body.collect().await.unwrap().to_bytes();
    Reply {
        status: parts.status,
        headers: parts.headers,
        body: String::from_utf8_lossy(&bytes).into_owned(),
    }
}

fn request(method: Method, path: &str, cookie: Option<&str>) -> Request<Body> {
    let mut b = Request::builder()
        .method(method.clone())
        .uri(path)
        .header(HOST, PUBLIC_HOST);
    if !matches!(method, Method::GET | Method::HEAD) {
        b = b.header(ORIGIN, PUBLIC_ORIGIN);
    }
    if let Some(c) = cookie {
        b = b.header(COOKIE, c);
    }
    b.body(Body::empty()).unwrap()
}

fn login_request(password: &str, address: &str) -> Request<Body> {
    Request::builder()
        .method(Method::POST)
        .uri("/larkcia/api/login")
        .header(HOST, PUBLIC_HOST)
        .header(ORIGIN, PUBLIC_ORIGIN)
        .header(CONTENT_TYPE, "application/json")
        .header("x-kicklarkcia-adres", address)
        .body(Body::from(
            serde_json::json!({ "password": password }).to_string(),
        ))
        .unwrap()
}

async fn signed_in_cookie(site: &Site) -> String {
    site.state
        .remote
        .set_password(PASSWORD.to_string())
        .await
        .unwrap();
    let reply = send(&site.public, login_request(PASSWORD, "203.0.113.7")).await;
    assert_eq!(reply.status, StatusCode::NO_CONTENT, "{}", reply.body);
    let cookie = reply.headers[SET_COOKIE].to_str().unwrap();
    for part in ["HttpOnly", "Secure", "SameSite=Lax", "Path=/larkcia;"] {
        assert!(cookie.contains(part), "{cookie} lacks {part}");
    }
    cookie.split(';').next().unwrap().to_string()
}

/// Every route in the app, read from its source so that a new one cannot be forgotten.
fn all_routes() -> Vec<String> {
    let source = include_str!("../src/lib.rs");
    let routes: Vec<String> = source
        .split(".route(")
        .skip(1)
        .map(|r| {
            let path = r.split('"').nth(1).unwrap();
            path.replace("{id}", "1")
        })
        .collect();
    assert!(routes.len() > 25, "{routes:?}");
    routes
}

#[tokio::test]
async fn nothing_but_the_login_page_is_reachable_without_a_session() {
    let site = site();
    site.state
        .remote
        .set_password(PASSWORD.to_string())
        .await
        .unwrap();
    let open = [
        "/static/styles.css",
        "/static/rubik.ttf",
        "/static/favicon.svg",
    ];
    for cookie in [
        None,
        Some("__Secure-kicklarkcia="),
        Some("__Secure-kicklarkcia=0000"),
    ] {
        for route in all_routes() {
            for method in [
                Method::GET,
                Method::HEAD,
                Method::POST,
                Method::PUT,
                Method::DELETE,
                Method::OPTIONS,
            ] {
                let reading = matches!(method, Method::GET | Method::HEAD);
                let req = request(method.clone(), &format!("/larkcia{route}"), cookie);
                let reply = send(&site.public, req).await;
                let expected = if reading && open.contains(&route.as_str()) {
                    StatusCode::OK
                } else if reading && route == "/" {
                    StatusCode::SEE_OTHER
                } else {
                    StatusCode::UNAUTHORIZED
                };
                assert_eq!(reply.status, expected, "{method} {route} {cookie:?}");
                assert!(reply.headers.contains_key("content-security-policy"));
            }
        }
    }
    // Other spellings of a protected path do not get through either.
    for path in [
        "/larkcia//api/clips",
        "/larkcia/%61pi/clips",
        "/larkcia/static/../api/clips",
        "/larkcia/giris/../api/clips",
        "/larkcia/api/remote/password",
    ] {
        let reply = send(&site.public, request(Method::GET, path, None)).await;
        assert_eq!(reply.status, StatusCode::UNAUTHORIZED, "{path}");
    }
}

#[tokio::test]
async fn a_session_opens_the_site_under_its_path_until_it_is_ended() {
    let site = site();
    let cookie = signed_in_cookie(&site).await;
    let c = Some(cookie.as_str());

    let page = send(&site.public, request(Method::GET, "/larkcia/", c)).await;
    assert_eq!(page.status, StatusCode::OK);
    assert!(
        !page.body.contains("=\"/"),
        "page links must be relative: {}",
        page.body
    );
    for path in [
        "/larkcia/static/app.js",
        "/larkcia/api/status",
        "/larkcia/api/clips?recording_id=1",
        "/larkcia/api/settings",
    ] {
        let reply = send(&site.public, request(Method::GET, path, c)).await;
        assert_eq!(reply.status, StatusCode::OK, "{path}: {}", reply.body);
        let cache = reply.headers[CACHE_CONTROL].to_str().unwrap();
        assert!(!cache.contains("public"), "{path}: {cache}");
    }

    // Only one address form, and nothing outside the path.
    let reply = send(&site.public, request(Method::GET, "/larkcia", c)).await;
    assert_eq!(reply.status, StatusCode::SEE_OTHER);
    assert_eq!(reply.headers[LOCATION], "/larkcia/");
    for path in [
        "/",
        "/api/status",
        "/larkcia2/api/status",
        "/larkciaapi/status",
    ] {
        let reply = send(&site.public, request(Method::GET, path, c)).await;
        assert_eq!(reply.status, StatusCode::NOT_FOUND, "{path}");
    }

    // The password can only be changed on the computer itself.
    let req = request(Method::PUT, "/larkcia/api/remote/password", c);
    assert_eq!(send(&site.public, req).await.status, StatusCode::NOT_FOUND);
    let info = send(&site.public, request(Method::GET, "/larkcia/api/remote", c)).await;
    assert_eq!(info.body, r#"{"remote":true}"#);

    let out = request(Method::POST, "/larkcia/api/logout", c);
    assert_eq!(send(&site.public, out).await.status, StatusCode::NO_CONTENT);
    let after = send(&site.public, request(Method::GET, "/larkcia/api/status", c)).await;
    assert_eq!(after.status, StatusCode::UNAUTHORIZED);
}

#[tokio::test]
async fn a_new_password_signs_everybody_out() {
    let site = site();
    let cookie = signed_in_cookie(&site).await;
    let req = Request::builder()
        .method(Method::PUT)
        .uri("/api/remote/password")
        .header(HOST, "127.0.0.1:4949")
        .header(ORIGIN, "http://127.0.0.1:4949")
        .header(CONTENT_TYPE, "application/json")
        .body(Body::from(r#"{"password":"baska bir sifre"}"#))
        .unwrap();
    assert_eq!(send(&site.local, req).await.status, StatusCode::NO_CONTENT);

    let req = request(Method::GET, "/larkcia/api/status", Some(&cookie));
    assert_eq!(
        send(&site.public, req).await.status,
        StatusCode::UNAUTHORIZED
    );
    let reply = send(&site.public, login_request(PASSWORD, "203.0.113.7")).await;
    assert_eq!(reply.status, StatusCode::UNAUTHORIZED);

    let stored = std::fs::read_to_string(site.dir.path().join("uzak-giris.json")).unwrap();
    assert!(stored.contains("$argon2id$"));
    assert!(!stored.contains("baska bir sifre"));
}

#[tokio::test]
async fn wrong_host_or_origin_is_refused_even_with_a_session() {
    let site = site();
    let cookie = signed_in_cookie(&site).await;

    for host in [
        "baska.com",
        "ornek.com:443",
        "127.0.0.1:4949",
        "localhost:4952",
        "xornek.com",
    ] {
        let req = Request::builder()
            .uri("/larkcia/api/status")
            .header(HOST, host)
            .header("x-forwarded-host", PUBLIC_HOST)
            .header(COOKIE, &cookie)
            .body(Body::empty())
            .unwrap();
        assert_eq!(
            send(&site.public, req).await.status,
            StatusCode::FORBIDDEN,
            "{host}"
        );
    }
    for origin in [
        None,
        Some("null"),
        Some("http://ornek.com"),
        Some("https://ornek.com.kotu.net"),
        Some("http://127.0.0.1:4949"),
    ] {
        let mut b = Request::builder()
            .method(Method::POST)
            .uri("/larkcia/api/logout")
            .header(HOST, PUBLIC_HOST)
            .header(COOKIE, &cookie);
        if let Some(o) = origin {
            b = b.header(ORIGIN, o);
        }
        let reply = send(&site.public, b.body(Body::empty()).unwrap()).await;
        assert_eq!(reply.status, StatusCode::FORBIDDEN, "{origin:?}");
    }

    // The public name opens nothing on the local site, which has no login.
    let req = request(Method::GET, "/api/status", Some(&cookie));
    assert_eq!(send(&site.local, req).await.status, StatusCode::FORBIDDEN);
}

#[tokio::test]
async fn guessing_is_stopped_per_address_and_the_right_password_waits_too() {
    let site = site();
    site.state
        .remote
        .set_password(PASSWORD.to_string())
        .await
        .unwrap();
    for _ in 0..5 {
        let reply = send(&site.public, login_request("yanlis", "198.51.100.1")).await;
        assert_eq!(reply.status, StatusCode::UNAUTHORIZED);
    }
    let reply = send(&site.public, login_request(PASSWORD, "198.51.100.1")).await;
    assert_eq!(reply.status, StatusCode::TOO_MANY_REQUESTS);
    assert!(reply.headers.contains_key(RETRY_AFTER));
    // Somebody else and the local site are not affected.
    let reply = send(&site.public, login_request(PASSWORD, "198.51.100.2")).await;
    assert_eq!(reply.status, StatusCode::NO_CONTENT);
    let req = Request::builder()
        .uri("/api/status")
        .header(HOST, "127.0.0.1:4949")
        .body(Body::empty())
        .unwrap();
    assert_eq!(send(&site.local, req).await.status, StatusCode::OK);
}

async fn guess(remote: &RemoteAccess, address: &str, now: i64) -> LoginError {
    remote
        .sign_in("yanlis".to_string(), address, now)
        .await
        .unwrap_err()
}

fn reload(dir: &Path) -> RemoteAccess {
    RemoteAccess::load(dir)
}

#[tokio::test]
async fn waiting_grows_survives_a_restart_and_covers_many_addresses() {
    let dir = TempDir::new().unwrap();
    let remote = reload(dir.path());
    let mut now = 1_800_000_000;
    assert_eq!(guess(&remote, "a", now).await, LoginError::NoPassword);
    assert!(remote.set_password("12345".to_string()).await.is_err());
    remote.set_password(PASSWORD.to_string()).await.unwrap();

    for _ in 0..5 {
        assert_eq!(guess(&remote, "a", now).await, LoginError::Wrong);
    }
    assert_eq!(guess(&remote, "a", now).await, LoginError::Wait(60));

    let remote = reload(dir.path());
    assert_eq!(guess(&remote, "a", now).await, LoginError::Wait(60));
    now += 60;
    assert_eq!(guess(&remote, "a", now).await, LoginError::Wrong);
    assert_eq!(guess(&remote, "a", now).await, LoginError::Wait(120));

    // A new address for every guess runs into the limit for everybody.
    for i in 0..14 {
        assert_eq!(
            guess(&remote, &format!("b{i}"), now).await,
            LoginError::Wrong
        );
    }
    assert_eq!(guess(&remote, "yeni", now).await, LoginError::Wait(300));
    let remote = reload(dir.path());
    let right = remote.sign_in(PASSWORD.to_string(), "yeni", now).await;
    assert_eq!(right.unwrap_err(), LoginError::Wait(300));

    // How many guesses fit into 30 days when somebody never stops trying?
    let end = now + 30 * 24 * 60 * 60;
    let mut guesses = 0;
    while now < end {
        match guess(&remote, &format!("c{guesses}"), now).await {
            LoginError::Wait(sec) => now += sec,
            _ => guesses += 1,
        }
    }
    assert!(guesses < 200, "{guesses} guesses in 30 days");

    // The right password works as soon as the waiting is over.
    now += 24 * 60 * 60;
    assert!(remote
        .sign_in(PASSWORD.to_string(), "yeni", now)
        .await
        .is_ok());
}

#[tokio::test]
async fn parallel_guesses_are_all_counted() {
    let dir = TempDir::new().unwrap();
    let remote = Arc::new(reload(dir.path()));
    remote.set_password(PASSWORD.to_string()).await.unwrap();
    let tasks: Vec<_> = (0..12)
        .map(|_| {
            let remote = remote.clone();
            tokio::spawn(async move { guess(&remote, "a", 1_800_000_000).await })
        })
        .collect();
    let mut wrong = 0;
    for task in tasks {
        if task.await.unwrap() == LoginError::Wrong {
            wrong += 1;
        }
    }
    assert_eq!(wrong, 5);
}

#[test]
fn only_clean_https_addresses_are_accepted() {
    let c = RemoteConfig::new("https://xanaphian.com/larkcia/", 4952).unwrap();
    assert_eq!(c.base_path, "/larkcia");
    assert_eq!(c.public_url(), "https://xanaphian.com/larkcia/");
    for bad in [
        "http://ornek.com/a",
        "https://",
        "https://ornek.com/a/b",
        "https://a@ornek.com/a",
        "https://ornek.com:8443/a",
    ] {
        assert!(RemoteConfig::new(bad, 4952).is_err(), "{bad}");
    }
}
