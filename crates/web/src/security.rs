use axum::body::Body;
use axum::extract::State;
use axum::http::header::AsHeaderName;
use axum::http::header::{
    HeaderName, HeaderValue, CONTENT_LENGTH, CONTENT_SECURITY_POLICY, CONTENT_TYPE, HOST, ORIGIN,
    REFERRER_POLICY, TRANSFER_ENCODING, X_CONTENT_TYPE_OPTIONS, X_FRAME_OPTIONS,
};
use axum::http::{Method, Request, StatusCode};
use axum::middleware::Next;
use axum::response::{IntoResponse, Response};
use serde_json::json;

use crate::AppState;

const CSP_VALUE: &str = "default-src 'self'; script-src 'self'; style-src 'self'; font-src 'self'; img-src 'self' data: blob:; media-src 'self'; connect-src 'self'; object-src 'none'; base-uri 'self'; form-action 'self'; frame-ancestors 'none'";

pub async fn security_middleware(
    State(state): State<AppState>,
    req: Request<Body>,
    next: Next,
) -> Response {
    let port = state.port;
    let headers = req.headers();

    if !is_valid_host(headers, port) {
        return with_security_headers(json_error(
            StatusCode::FORBIDDEN,
            "Geçersiz Host başlığı. Sunucuya yalnızca yerel adresten erişilebilir.",
        ));
    }

    let is_state_changing = !matches!(*req.method(), Method::GET | Method::HEAD | Method::OPTIONS);

    if is_state_changing {
        if !is_valid_origin(headers, port) {
            return with_security_headers(json_error(
                StatusCode::FORBIDDEN,
                "Geçersiz veya eksik Origin başlığı.",
            ));
        }

        if !is_allowed_json_body(headers) {
            return with_security_headers(json_error(
                StatusCode::UNSUPPORTED_MEDIA_TYPE,
                "Yalnızca application/json içerik türü desteklenir.",
            ));
        }
    }

    let response = next.run(req).await;
    with_security_headers(response)
}

fn is_valid_host(headers: &axum::http::HeaderMap, port: u16) -> bool {
    let mut all = headers.get_all(HOST).iter();
    let Some(first) = all.next() else {
        return false;
    };
    if all.next().is_some() {
        return false;
    }

    let Ok(raw) = first.to_str() else {
        return false;
    };

    let expected_ip = format!("127.0.0.1:{port}");
    let expected_local = format!("localhost:{port}");

    raw == expected_ip || raw.eq_ignore_ascii_case(&expected_local)
}

fn is_valid_origin(headers: &axum::http::HeaderMap, port: u16) -> bool {
    let mut all = headers.get_all(ORIGIN).iter();
    let Some(first) = all.next() else {
        return false;
    };
    if all.next().is_some() {
        return false;
    }

    let Ok(raw) = first.to_str() else {
        return false;
    };

    let expected_ip = format!("http://127.0.0.1:{port}");
    let expected_local = format!("http://localhost:{port}");

    raw.eq_ignore_ascii_case(&expected_ip) || raw.eq_ignore_ascii_case(&expected_local)
}

pub(crate) fn is_allowed_json_body(headers: &axum::http::HeaderMap) -> bool {
    if let Some(ct_val) = headers.get(CONTENT_TYPE) {
        let Ok(ct_str) = ct_val.to_str() else {
            return false;
        };
        let media_type = ct_str.split(';').next().unwrap_or("").trim();
        return media_type.eq_ignore_ascii_case("application/json");
    }

    // No Content-Type header: allow only if the request has no body.
    if headers.contains_key(TRANSFER_ENCODING) {
        return false;
    }

    if let Some(len_val) = headers.get(CONTENT_LENGTH) {
        let Ok(len_str) = len_val.to_str() else {
            return false;
        };
        let Ok(len) = len_str.trim().parse::<u64>() else {
            return false;
        };
        return len == 0;
    }

    true
}

/// Value of a header that is present exactly once.
pub(crate) fn single_header(
    headers: &axum::http::HeaderMap,
    name: impl AsHeaderName,
) -> Option<&str> {
    let mut all = headers.get_all(name).iter();
    let first = all.next()?;
    if all.next().is_some() {
        return None;
    }
    first.to_str().ok()
}

pub(crate) fn json_error(status: StatusCode, message: &str) -> Response {
    let body = serde_json::to_string(&json!({ "error": message }))
        .unwrap_or_else(|_| r#"{"error":"İstek reddedildi."}"#.to_string());
    (
        status,
        [(
            CONTENT_TYPE,
            HeaderValue::from_static("application/json; charset=utf-8"),
        )],
        body,
    )
        .into_response()
}

pub fn with_security_headers(mut response: Response) -> Response {
    let headers = response.headers_mut();
    headers.insert(CONTENT_SECURITY_POLICY, HeaderValue::from_static(CSP_VALUE));
    headers.insert(X_CONTENT_TYPE_OPTIONS, HeaderValue::from_static("nosniff"));
    headers.insert(X_FRAME_OPTIONS, HeaderValue::from_static("DENY"));
    headers.insert(REFERRER_POLICY, HeaderValue::from_static("no-referrer"));
    // Ensure Cross-Origin-Resource-Policy is same-origin
    headers.insert(
        HeaderName::from_static("cross-origin-resource-policy"),
        HeaderValue::from_static("same-origin"),
    );
    response
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::http::HeaderMap;

    #[test]
    fn host_validation_accepts_only_loopback_with_exact_port() {
        let mut h = HeaderMap::new();
        h.insert(HOST, HeaderValue::from_static("127.0.0.1:4949"));
        assert!(is_valid_host(&h, 4949));

        h.insert(HOST, HeaderValue::from_static("LOCALHOST:4949"));
        assert!(is_valid_host(&h, 4949));

        h.insert(HOST, HeaderValue::from_static("127.0.0.1:4950"));
        assert!(!is_valid_host(&h, 4949));

        h.insert(HOST, HeaderValue::from_static("evil.com:4949"));
        assert!(!is_valid_host(&h, 4949));

        h.insert(HOST, HeaderValue::from_static("localhost"));
        assert!(!is_valid_host(&h, 4949));

        assert!(!is_valid_host(&HeaderMap::new(), 4949));
    }

    #[test]
    fn origin_validation_requires_http_loopback_with_exact_port() {
        let mut h = HeaderMap::new();
        h.insert(ORIGIN, HeaderValue::from_static("http://127.0.0.1:4949"));
        assert!(is_valid_origin(&h, 4949));

        h.insert(ORIGIN, HeaderValue::from_static("http://localhost:4949"));
        assert!(is_valid_origin(&h, 4949));

        h.insert(ORIGIN, HeaderValue::from_static("https://127.0.0.1:4949"));
        assert!(!is_valid_origin(&h, 4949));

        h.insert(ORIGIN, HeaderValue::from_static("http://evil.example"));
        assert!(!is_valid_origin(&h, 4949));

        h.insert(ORIGIN, HeaderValue::from_static("null"));
        assert!(!is_valid_origin(&h, 4949));

        assert!(!is_valid_origin(&HeaderMap::new(), 4949));
    }
}
