//! The web app, served on the API's port (`STRUCT_WEB_DIR`).
//!
//! The directory is a build of `web/app` (its `dist/`). It is read once when the server starts and
//! kept in memory, so a request never touches the disk. A `GET` or `HEAD` for a path outside
//! `/api`, `/mcp` and `/.well-known` is answered from it: the file at that path, else `index.html`, so a deep link
//! such as `/monitors/m1` loads the app, which then routes. Missing files under `/assets/` are 404,
//! never the page. Every other request reaches the API unchanged, which answers paths it does not
//! know with its own 404.

use std::collections::HashMap;
use std::path::Path;
use std::sync::Arc;

use axum::body::{Body, Bytes};
use axum::extract::{Request, State};
use axum::http::header::{
    CACHE_CONTROL, CONTENT_LENGTH, CONTENT_SECURITY_POLICY, CONTENT_TYPE, REFERRER_POLICY,
    X_CONTENT_TYPE_OPTIONS, X_FRAME_OPTIONS,
};
use axum::http::{HeaderValue, Method, StatusCode};
use axum::middleware::Next;
use axum::response::Response;
use axum::Router;

/// The most the directory may hold, in files and in bytes: a build is a few megabytes.
pub const MAX_FILES: usize = 4_096;
pub const MAX_BYTES: u64 = 256 * 1024 * 1024;

/// Content-hashed build output, which never changes under its name.
const ASSETS: &str = "assets/";

/// One file of the build.
#[derive(Clone, Debug)]
struct File {
    body: Bytes,
    content_type: &'static str,
}

/// A build of the web app, in memory.
#[derive(Debug)]
pub struct WebApp {
    files: HashMap<String, File>,
}

impl WebApp {
    /// Every regular file under `dir`, by its path relative to it. Files and directories whose
    /// names start with `.` are left out. A directory without `index.html`, one that can't be
    /// read, or one larger than [`MAX_FILES`] or [`MAX_BYTES`] is refused.
    pub fn load(dir: &Path) -> Result<WebApp, String> {
        let mut files = HashMap::new();
        let mut bytes = 0u64;
        let mut pending = vec![(dir.to_path_buf(), String::new())];
        while let Some((at, prefix)) = pending.pop() {
            let entries = std::fs::read_dir(&at).map_err(|e| format!("{}: {e}", at.display()))?;
            for entry in entries {
                let entry = entry.map_err(|e| format!("{}: {e}", at.display()))?;
                let name = entry.file_name();
                let Some(name) = name.to_str() else {
                    return Err(format!("{}: a name that is not UTF-8", at.display()));
                };
                if name.starts_with('.') {
                    continue;
                }
                let path = entry.path();
                let kind =
                    std::fs::metadata(&path).map_err(|e| format!("{}: {e}", path.display()))?;
                let relative = format!("{prefix}{name}");
                if kind.is_dir() {
                    pending.push((path, format!("{relative}/")));
                } else if kind.is_file() {
                    bytes += kind.len();
                    if files.len() >= MAX_FILES || bytes > MAX_BYTES {
                        return Err(format!(
                            "{}: more than {MAX_FILES} files or {MAX_BYTES} bytes",
                            dir.display()
                        ));
                    }
                    let body =
                        std::fs::read(&path).map_err(|e| format!("{}: {e}", path.display()))?;
                    let content_type = content_type(&relative);
                    files.insert(
                        relative,
                        File {
                            body: Bytes::from(body),
                            content_type,
                        },
                    );
                }
            }
        }
        if !files.contains_key("index.html") {
            return Err(format!("{}: no index.html", dir.display()));
        }
        Ok(WebApp { files })
    }

    /// The answer for `path`, a request's path, or `None` when the request is the API's.
    fn answer(&self, method: &Method, path: &str) -> Option<Response> {
        if (method != Method::GET && method != Method::HEAD) || is_api(path) {
            return None;
        }
        let relative = path.trim_start_matches('/');
        let (name, file) = match self.files.get_key_value(relative) {
            Some((name, file)) => (name.as_str(), file),
            None if relative.starts_with(ASSETS) => return Some(not_found()),
            None => ("index.html", &self.files["index.html"]),
        };
        let cache = if name.starts_with(ASSETS) {
            "public, max-age=31536000, immutable"
        } else {
            "no-cache"
        };
        let body = if method == Method::HEAD {
            Body::empty()
        } else {
            Body::from(file.body.clone())
        };
        let mut response = Response::new(body);
        let headers = response.headers_mut();
        headers.insert(CONTENT_TYPE, HeaderValue::from_static(file.content_type));
        headers.insert(CONTENT_LENGTH, HeaderValue::from(file.body.len()));
        headers.insert(CACHE_CONTROL, HeaderValue::from_static(cache));
        secure(&mut response);
        Some(response)
    }
}

/// The API's paths, the MCP server's and the server's own `/.well-known` documents (the CLI's
/// device login reads one), which the web app never answers.
fn is_api(path: &str) -> bool {
    ["/api", "/mcp", "/.well-known"].iter().any(|root| {
        path.strip_prefix(root)
            .is_some_and(|rest| rest.is_empty() || rest.starts_with('/'))
    })
}

fn not_found() -> Response {
    let mut response = Response::new(Body::from("Not found\n"));
    *response.status_mut() = StatusCode::NOT_FOUND;
    response.headers_mut().insert(
        CONTENT_TYPE,
        HeaderValue::from_static("text/plain; charset=utf-8"),
    );
    response
        .headers_mut()
        .insert(CACHE_CONTROL, HeaderValue::from_static("no-cache"));
    secure(&mut response);
    response
}

/// The headers the API's answers carry too: no framing, no sniffing, no referrer.
fn secure(response: &mut Response) {
    let headers = response.headers_mut();
    headers.insert(
        CONTENT_SECURITY_POLICY,
        HeaderValue::from_static("frame-ancestors 'none'"),
    );
    headers.insert(X_FRAME_OPTIONS, HeaderValue::from_static("DENY"));
    headers.insert(X_CONTENT_TYPE_OPTIONS, HeaderValue::from_static("nosniff"));
    headers.insert(REFERRER_POLICY, HeaderValue::from_static("no-referrer"));
}

fn content_type(name: &str) -> &'static str {
    let extension = name.rsplit_once('.').map_or("", |(_, e)| e);
    match extension.to_ascii_lowercase().as_str() {
        "html" => "text/html; charset=utf-8",
        "js" | "mjs" => "text/javascript; charset=utf-8",
        "css" => "text/css; charset=utf-8",
        "json" | "map" => "application/json",
        "webmanifest" => "application/manifest+json",
        "txt" => "text/plain; charset=utf-8",
        "svg" => "image/svg+xml",
        "png" => "image/png",
        "jpg" | "jpeg" => "image/jpeg",
        "gif" => "image/gif",
        "webp" => "image/webp",
        "ico" => "image/x-icon",
        "woff2" => "font/woff2",
        "woff" => "font/woff",
        "ttf" => "font/ttf",
        _ => "application/octet-stream",
    }
}

/// `router` with the web app in front of it: requests the app answers never reach it.
pub fn serve(router: Router, app: Arc<WebApp>) -> Router {
    router.layer(axum::middleware::from_fn_with_state(app, answer))
}

async fn answer(State(app): State<Arc<WebApp>>, request: Request, next: Next) -> Response {
    match app.answer(request.method(), request.uri().path()) {
        Some(response) => response,
        None => next.run(request).await,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn build() -> (std::path::PathBuf, WebApp) {
        let dir = std::env::temp_dir().join(format!("struct-web-{}", uuid()));
        std::fs::create_dir_all(dir.join("assets")).unwrap();
        std::fs::create_dir_all(dir.join(".hidden")).unwrap();
        std::fs::write(dir.join("index.html"), "<!doctype html><div id=root></div>").unwrap();
        std::fs::write(dir.join("favicon.svg"), "<svg/>").unwrap();
        std::fs::write(dir.join("assets/index-abc123.js"), "console.log(1)").unwrap();
        std::fs::write(dir.join(".hidden/secret"), "no").unwrap();
        let app = WebApp::load(&dir).unwrap();
        (dir, app)
    }

    fn uuid() -> String {
        format!("{}-{:?}", std::process::id(), std::thread::current().id())
            .replace(|c: char| !c.is_ascii_alphanumeric(), "")
    }

    async fn text(response: Response) -> String {
        let bytes = axum::body::to_bytes(response.into_body(), usize::MAX)
            .await
            .unwrap();
        String::from_utf8(bytes.to_vec()).unwrap()
    }

    #[tokio::test]
    async fn a_page_path_gets_the_app_and_a_file_gets_itself() {
        let (dir, app) = build();
        for path in [
            "/",
            "/services",
            "/services/checkout.v2",
            "/monitors/m1/edit",
        ] {
            let response = app.answer(&Method::GET, path).unwrap();
            assert_eq!(response.status(), StatusCode::OK, "{path}");
            assert_eq!(response.headers()[CONTENT_TYPE], "text/html; charset=utf-8");
            assert_eq!(response.headers()[CACHE_CONTROL], "no-cache");
            assert_eq!(response.headers()[X_FRAME_OPTIONS], "DENY");
            assert!(text(response).await.contains("id=root"), "{path}");
        }
        let script = app.answer(&Method::GET, "/assets/index-abc123.js").unwrap();
        assert_eq!(
            script.headers()[CONTENT_TYPE],
            "text/javascript; charset=utf-8"
        );
        assert_eq!(
            script.headers()[CACHE_CONTROL],
            "public, max-age=31536000, immutable"
        );
        assert_eq!(text(script).await, "console.log(1)");
        let icon = app.answer(&Method::GET, "/favicon.svg").unwrap();
        assert_eq!(icon.headers()[CONTENT_TYPE], "image/svg+xml");
        assert_eq!(icon.headers()[CACHE_CONTROL], "no-cache");
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[tokio::test]
    async fn the_api_and_mcp_paths_and_other_methods_are_not_the_apps() {
        let (dir, app) = build();
        for path in [
            "/api",
            "/api/",
            "/api/me",
            "/api/nothing/here",
            "/mcp",
            "/mcp/x",
            "/.well-known/oauth-authorization-server",
        ] {
            assert!(app.answer(&Method::GET, path).is_none(), "{path}");
        }
        for path in ["/apis", "/mcpx", "/x/api", "/.well-knownx"] {
            assert!(app.answer(&Method::GET, path).is_some(), "{path}");
        }
        for method in [Method::POST, Method::PUT, Method::DELETE, Method::OPTIONS] {
            assert!(app.answer(&method, "/").is_none(), "{method}");
        }
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[tokio::test]
    async fn a_missing_asset_and_a_hidden_file_are_not_the_page() {
        let (dir, app) = build();
        let missing = app.answer(&Method::GET, "/assets/index-old.js").unwrap();
        assert_eq!(missing.status(), StatusCode::NOT_FOUND);
        let hidden = app.answer(&Method::GET, "/.hidden/secret").unwrap();
        assert_eq!(hidden.status(), StatusCode::OK);
        assert!(text(hidden).await.contains("id=root"));
        let head = app.answer(&Method::HEAD, "/").unwrap();
        assert_eq!(head.headers()[CONTENT_LENGTH], "34");
        assert!(text(head).await.is_empty());
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn a_directory_without_the_page_is_refused() {
        let dir = std::env::temp_dir().join(format!("struct-web-empty-{}", uuid()));
        std::fs::create_dir_all(&dir).unwrap();
        let error = WebApp::load(&dir).unwrap_err();
        assert!(error.ends_with("no index.html"), "{error}");
        let missing = WebApp::load(&dir.join("absent")).unwrap_err();
        assert!(missing.contains("absent"), "{missing}");
        std::fs::remove_dir_all(dir).unwrap();
    }
}
