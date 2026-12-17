//! Static dashboard serving (lite.md section 7.4).
//!
//! The dashboard is the Next.js static export (`pnpm build:static`): every
//! route is a real file (`logs/index.html`, ...), so no SPA fallback to
//! `index.html` is needed. `/logs` redirects (307) to `/logs/`, unknown
//! pages get `404.html` with status 404, and unknown `/api/...` paths get a
//! JSON 404. Hashed build files under `/_next/static/` are cached for a
//! year; everything else is `no-cache`, so a new image shows up at once.
//!
//! Two guards sit in front of the file server: a path that starts with
//! more than one slash (or a backslash) is collapsed to one slash first, so
//! `//evil.example` never becomes a `Location: //evil.example/` redirect to
//! another site; and a path that resolves (through symlinks) outside the
//! dashboard folder gets the 404 page.

use std::convert::Infallible;
use std::path::{Path, PathBuf};

use axum::body::Body;
use axum::extract::Request;
use axum::http::uri::PathAndQuery;
use axum::http::{HeaderValue, StatusCode, Uri, header};
use axum::middleware::Next;
use axum::response::{Html, IntoResponse, Response};
use logai_api::models::ApiError;
use tower::ServiceExt;
use tower_http::services::{ServeDir, ServeFile};
use tower_http::set_status::SetStatus;

pub const IMMUTABLE: &str = "public, max-age=31536000, immutable";
pub const NO_CACHE: &str = "no-cache";

const MISSING_PAGE: &str = "<!doctype html><html><head><meta charset=\"utf-8\">\
<title>Stratum</title></head><body style=\"font-family:sans-serif;margin:3em\">\
<h1>Stratum</h1><p>The dashboard files were not found, but the API is running.</p>\
<p>Set <code>STRATUM_WEB_DIR</code> to the folder of the static dashboard build \
(<code>pnpm build:static</code> writes it to <code>dashboard/out</code>).</p>\
<p>Health: <a href=\"/health\">/health</a></p></body></html>";

/// Serves the files in `web_dir`, or a short notice when they are missing.
#[derive(Clone)]
pub struct Web {
    files: Option<Files>,
}

#[derive(Clone)]
struct Files {
    serve: ServeDir<SetStatus<ServeFile>>,
    /// The dashboard folder with every symlink resolved.
    root: PathBuf,
}

impl Web {
    pub fn new(web_dir: &Path) -> Self {
        let root = web_dir
            .join("index.html")
            .is_file()
            .then(|| web_dir.canonicalize().ok())
            .flatten();
        let files = root.map(|root| Files {
            serve: ServeDir::new(&root)
                .append_index_html_on_directories(true)
                .not_found_service(ServeFile::new(not_found_page(&root))),
            root,
        });
        Self { files }
    }

    pub fn has_files(&self) -> bool {
        self.files.is_some()
    }

    /// The router fallback: `/api/...` gets JSON, everything else a file.
    pub async fn handle(self, mut req: Request) -> Result<Response, Infallible> {
        if let Some(uri) = collapse_leading_slashes(req.uri()) {
            *req.uri_mut() = uri;
        }
        let path = req.uri().path();
        if crate::auth::is_api_path(path) {
            return Ok(ApiError::not_found("Not found").into_response());
        }
        match self.files {
            Some(Files { serve, root }) => {
                if escapes_root(&root, path).await {
                    tracing::warn!(
                        path,
                        "Refused a dashboard path that leads outside the dashboard folder"
                    );
                    let page = tokio::fs::read(not_found_page(&root))
                        .await
                        .unwrap_or_default();
                    return Ok((
                        StatusCode::NOT_FOUND,
                        [(header::CONTENT_TYPE, "text/html; charset=utf-8")],
                        page,
                    )
                        .into_response());
                }
                let response = serve.oneshot(req).await?;
                Ok(response.map(Body::new))
            }
            None if path == "/" => Ok(Html(MISSING_PAGE).into_response()),
            None => Ok((StatusCode::NOT_FOUND, Html(MISSING_PAGE)).into_response()),
        }
    }
}

fn not_found_page(web_dir: &Path) -> PathBuf {
    web_dir.join("404.html")
}

/// `//a//b?q` becomes `/a//b?q` (also for backslashes, which browsers
/// read as slashes). `None` when the path needs no change.
pub fn collapse_leading_slashes(uri: &Uri) -> Option<Uri> {
    let path = uri.path();
    let rest = path.trim_start_matches(['/', '\\']);
    if path.len() - rest.len() <= 1 && !path.starts_with('\\') {
        return None;
    }
    let mut fixed = format!("/{rest}");
    if let Some(q) = uri.query() {
        fixed.push('?');
        fixed.push_str(q);
    }
    let mut parts = uri.clone().into_parts();
    parts.path_and_query = Some(PathAndQuery::try_from(fixed).ok()?);
    Uri::from_parts(parts).ok()
}

/// True when the file or folder `path` names exists and resolves (through
/// symlinks) outside `root`, or when it is a folder whose `index.html`
/// does. Paths that do not exist are left to the file server (404).
pub async fn escapes_root(root: &Path, path: &str) -> bool {
    let decoded = percent_encoding::percent_decode_str(path).decode_utf8_lossy();
    let mut candidate = root.to_path_buf();
    for part in decoded.split(['/', '\\']) {
        match part {
            "" | "." => {}
            // The file server refuses `..` itself; nothing to resolve.
            ".." => return false,
            part => candidate.push(part),
        }
    }
    let Ok(resolved) = tokio::fs::canonicalize(&candidate).await else {
        return false;
    };
    if !resolved.starts_with(root) {
        return true;
    }
    if resolved.is_dir()
        && let Ok(index) = tokio::fs::canonicalize(resolved.join("index.html")).await
    {
        return !index.starts_with(root);
    }
    false
}

/// Sets `Cache-Control` on everything that is not an API answer.
pub async fn cache_headers(req: Request, next: Next) -> Response {
    let path = req.uri().path().to_string();
    let mut response = next.run(req).await;
    if crate::auth::is_api_path(&path) || path == "/health" {
        return response;
    }
    let immutable = path.starts_with("/_next/static/") && response.status().is_success();
    response.headers_mut().insert(
        header::CACHE_CONTROL,
        HeaderValue::from_static(if immutable { IMMUTABLE } else { NO_CACHE }),
    );
    response
}
