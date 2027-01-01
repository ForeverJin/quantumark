// 网页服务：axum 路由 + 会话鉴权 + 内嵌单页界面（无前端构建步骤）。

pub mod api;
mod auth;

pub use auth::hash_password;

use std::sync::Arc;

use axum::Router;
use axum::body::Body;
use axum::http::{HeaderValue, Method, Request, StatusCode, header};
use axum::middleware::{self, Next};
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post, put};

use crate::config::Config;
use crate::runner::Runner;
use crate::secrets::Sealer;
use crate::store::Store;

/// 会话最长闲置时间（秒）。
pub const SESSION_IDLE_SECS: i64 = 24 * 3600;

/// 应用状态。
pub struct AppState {
    pub store: Arc<Store>,
    pub sealer: Arc<Sealer>,
    pub runner: Runner,
    pub transfers: api::transfers::Cache,
    pub windows_pairings: api::devices::pairing::Pending,
    pub cloud_downloads: api::open::mcp::Pending,
    pub cloud_uploads: api::open::mcp::Uploads,
    pub device_progress: api::devices::ProgressCache,
    pub config: Config,
    /// 首次启动的设置码（没配置管理员密码时才有）
    pub setup_code: Option<String>,
}

impl AppState {
    /// 是否需要先设置管理员密码。
    pub fn needs_setup(&self) -> bool {
        self.store
            .get_setting("admin_password_hash")
            .ok()
            .flatten()
            .map(|s| s.trim().is_empty())
            .unwrap_or(true)
    }
}

/// 所有响应共用的安全头。
///
/// 前端没有内联脚本；样式仍有少量内联属性，因此 style-src 需要允许内联。
async fn security_headers(req: Request<Body>, next: Next) -> Response {
    let mut res = next.run(req).await;
    let headers = res.headers_mut();
    headers.insert(
        header::CONTENT_SECURITY_POLICY,
        HeaderValue::from_static(
            "default-src 'self'; script-src 'self'; style-src 'self' 'unsafe-inline'; img-src 'self' data:; connect-src 'self'; font-src 'self'; object-src 'none'; base-uri 'self'; frame-ancestors 'none'; form-action 'self'",
        ),
    );
    headers.insert(header::X_FRAME_OPTIONS, HeaderValue::from_static("DENY"));
    headers.insert(
        header::X_CONTENT_TYPE_OPTIONS,
        HeaderValue::from_static("nosniff"),
    );
    headers.insert(
        header::REFERRER_POLICY,
        HeaderValue::from_static("strict-origin-when-cross-origin"),
    );
    headers.insert(
        "permissions-policy",
        HeaderValue::from_static("camera=(), microphone=(), geolocation=()"),
    );
    headers.insert(header::CACHE_CONTROL, HeaderValue::from_static("no-store"));
    res
}

pub fn router(state: Arc<AppState>) -> Router {
    let protected = Router::new()
        .route("/api/windows-skill", get(|| async {
            (
                [
                    (header::CONTENT_TYPE, "application/zip"),
                    (header::CONTENT_DISPOSITION, "attachment; filename=\"quantumark-windows.zip\""),
                ],
                include_bytes!("../../skills/quantumark-windows.zip").as_slice(),
            )
        }))
        .route("/api/agent-skill", get(|| async {
            (
                [
                    (header::CONTENT_TYPE, "application/zip"),
                    (header::CONTENT_DISPOSITION, "attachment; filename=\"quantumark.zip\""),
                ],
                include_bytes!("../../skills/quantumark.zip").as_slice(),
            )
        }))
        .route("/api/mac-shortcut", get(|| async {
            // 直接访问下载地址时没有网页链接的 download 属性，需保留 macOS 识别的扩展名。
            (
                [(header::CONTENT_DISPOSITION, "attachment; filename=\"QuantumArk.shortcut\"")],
                include_bytes!("../../scripts/client-push/QuantumArk.shortcut").as_slice(),
            )
        }))
        .route("/api/mac-command", get(|| async {
            include_str!("../../scripts/client-push/mac-shortcut.zsh")
        }))
        .route("/api/devices", get(api::devices::list).post(api::devices::create))
        .route("/api/devices/progress", get(api::devices::progress))
        .route("/api/devices/default", put(api::devices::set_default))
        .route("/api/devices/{id}", post(api::devices::change))
        .route("/api/devices/{id}/install", post(api::devices::install))
        .route("/api/access-keys", get(api::open::keys).post(api::open::create_key))
        .route("/api/access-keys/{id}", axum::routing::delete(api::open::revoke))
        .route("/api/overview", get(api::overview))
        .route(
            "/api/sessions",
            get(api::operations::sessions).post(api::operations::sign_out_others),
        )
        .route(
            "/api/alerts",
            get(api::operations::alerts).put(api::operations::save_alerts),
        )
        .route("/api/alerts/test", post(api::operations::test))
        .route("/api/jobs/{id}/drill/stop", post(api::operations::stop))
        .route(
            "/api/jobs/{id}/drill",
            get(api::operations::drill)
                .post(api::operations::start)
                .put(api::operations::schedule),
        )
        .route("/api/password", post(api::change_password))
        // 目的地
        .route(
            "/api/destinations",
            get(api::list_destinations).post(api::create_destination),
        )
        .route(
            "/api/destinations/probe",
            post(api::probe_unsaved_destination),
        )
        .route(
            "/api/destinations/{id}",
            put(api::update_destination).delete(api::delete_destination),
        )
        .route("/api/destinations/{id}/probe", post(api::probe_destination))
        .route(
            "/api/destinations/{id}/selftest",
            post(api::selftest_destination),
        )
        .route(
            "/api/destinations/{id}/sync-manifest",
            post(api::sync_destination_manifest),
        )
        .route("/api/token/create", post(api::create_cd2_token))
        // 灾难恢复
        .route("/api/restore/inspect", post(api::restore_inspect))
        .route(
            "/api/restore/browse-remote",
            post(api::restore_browse_remote),
        )
        .route("/api/restore/check-path", post(api::restore_check_path))
        .route("/api/restore/test-mysql", post(api::restore_test_mysql))
        .route("/api/restore/start", post(api::restore_start))
        .route("/api/restore/runs", get(api::list_restores))
        .route("/api/restore/runs/{id}", get(api::get_restore))
        .route("/api/restore/runs/{id}/log", get(api::restore_log))
        .route("/api/restore/runs/{id}/stop", post(api::stop_restore))
        .route(
            "/api/restore/runs/{id}/enable-candidates",
            get(api::restore_enable_candidates),
        )
        .route(
            "/api/restore/runs/{id}/enable",
            post(api::enable_restored_jobs),
        )
        // 任务
        .route("/api/jobs", get(api::list_jobs).post(api::create_job))
        .route(
            "/api/jobs/{id}",
            put(api::update_job).delete(api::delete_job),
        )
        .route("/api/jobs/{id}/enabled", put(api::set_job_enabled))
        .route("/api/jobs/{id}/run", post(api::run_job))
        .route("/api/jobs/{id}/stop", post(api::stop_job))
        .route("/api/jobs/{id}/dry-run", post(api::dry_run_job))
        .route("/api/jobs/{id}/reset-index", post(api::reset_index))
        // 多设备入站（投递队列）。静态段 /source 必须注册在 {id} 之前，
        // 否则 "source" 会先被当成 id 解析（解析失败返回 400 而不是入站源）。
        .route(
            "/api/inbound/source",
            get(api::inbound_source_get)
                .put(api::inbound_source_put)
                .delete(api::inbound_source_delete),
        )
        .route(
            "/api/inbound",
            get(api::inbound_overview).post(api::create_inbound_job),
        )
        .route(
            "/api/inbound/{id}",
            get(api::inbound_detail).put(api::update_inbound_job),
        )
        .route(
            "/api/inbound/{id}/failures/release",
            post(api::inbound_release_failures),
        )
        .route(
            "/api/inbound/{id}/deletions/confirm",
            post(api::inbound_confirm_deletions),
        )
        .route(
            "/api/inbound/{id}/deletions/reject",
            post(api::inbound_reject_deletions),
        )
        .route(
            "/api/inbound/{id}/devices/trust",
            post(api::inbound_trust_devices),
        )
        .route("/api/inbound/{id}/devices/receipt", put(api::set_device_receipt))
        // 多根目录转移脚本：只读 Store + 纯函数，绝不调用 Destination。
        .route("/api/inbound/{id}/plan", post(api::inbound_plan))
        // 运行记录
        .route("/api/runs", get(api::list_runs))
        .route("/api/runs/{id}", get(api::get_run))
        .route("/api/runs/{id}/log", get(api::run_log))
        // 设置与工具
        .route("/api/policy", get(api::get_policy).put(api::set_policy))
        .route("/api/age/keygen", post(api::age_keygen))
        .route("/api/browse", get(api::browse_local))
        .layer(middleware::from_fn_with_state(state.clone(), require_auth));

    Router::new()
        .route("/", get(index))
        .route("/static/app.js", script(include_str!("ui/app.js")))
        .route(
            "/static/dashboard.js",
            script(include_str!("ui/dashboard.js")),
        )
        .route("/static/polling.js", script(include_str!("ui/polling.js")))
        .route(
            "/static/device-settings.js",
            script(include_str!("ui/device-settings.js")),
        )
        .route(
            "/static/extensions.js",
            script(include_str!("ui/extensions.js")),
        )
        .route("/static/preview.js", script(include_str!("ui/preview.js")))
        .route("/static/style.css", get(style_css))
        .route("/health", get(health))
        .route("/api/login", post(api::login))
        .route("/api/logout", post(api::logout))
        .route("/api/me", get(api::me))
        .route("/api/setup", post(api::setup))
        // 设备只读接口使用单独的设备凭据，不接受管理员 Cookie。
        .route("/api/inbound/{id}/receipts", post(api::device_receipts))
        .route("/api/windows-pair/{id}", post(api::devices::pairing::redeem))
        .route("/api/device-sync/{id}", post(api::devices::sync))
        .merge(api::open::mcp::routes(state.clone()))
        .nest("/api/v1", api::open::routes(state.clone()))
        .merge(protected)
        .layer(middleware::from_fn(security_headers))
        .with_state(state)
}

async fn index() -> impl IntoResponse {
    (
        [(header::CONTENT_TYPE, "text/html; charset=utf-8")],
        include_str!("ui/index.html"),
    )
}

fn script(source: &'static str) -> axum::routing::MethodRouter<Arc<AppState>> {
    get(move || async move {
        (
            [(
                header::CONTENT_TYPE,
                "application/javascript; charset=utf-8",
            )],
            source,
        )
    })
}

async fn style_css() -> impl IntoResponse {
    (
        [(header::CONTENT_TYPE, "text/css; charset=utf-8")],
        include_str!("ui/style.css"),
    )
}

async fn health() -> impl IntoResponse {
    "ok"
}

/// 受保护路由的中间件：校验会话；写操作额外校验 CSRF 头。
async fn require_auth(
    axum::extract::State(state): axum::extract::State<Arc<AppState>>,
    req: Request<Body>,
    next: Next,
) -> Response {
    let Some(token) = cookie_value(req.headers(), "qm_session") else {
        return unauthorized();
    };

    let csrf_token = match state.store.get_session(&token) {
        Ok(Some((csrf, last_seen))) => {
            let now = crate::store::now();
            if now - last_seen > SESSION_IDLE_SECS {
                let _ = state.store.drop_session(&token);
                return unauthorized();
            }
            // 最多每分钟写一次 last_seen，避免每个请求都写库
            if now - last_seen >= 60 {
                let _ = state.store.touch_session(&token, now);
            }
            csrf
        }
        Ok(None) => return unauthorized(),
        Err(e) => {
            tracing::error!("读取会话失败: {e}");
            return unauthorized();
        }
    };

    if !matches!(*req.method(), Method::GET | Method::HEAD | Method::OPTIONS) {
        let csrf = req
            .headers()
            .get("x-qm-csrf")
            .and_then(|v| v.to_str().ok())
            .unwrap_or("");
        if csrf.is_empty() || csrf != csrf_token {
            return (
                StatusCode::FORBIDDEN,
                axum::Json(serde_json::json!({"error": "CSRF 校验失败，请刷新页面"})),
            )
                .into_response();
        }
    }

    next.run(req).await
}

fn unauthorized() -> Response {
    (
        StatusCode::UNAUTHORIZED,
        axum::Json(serde_json::json!({"error": "未登录或会话已过期"})),
    )
        .into_response()
}

/// 从 Cookie 头里取一个值。
pub fn cookie_value(headers: &axum::http::HeaderMap, name: &str) -> Option<String> {
    let raw = headers.get(header::COOKIE)?.to_str().ok()?;
    raw.split(';')
        .filter_map(|part| part.trim().split_once('='))
        .find(|(k, _)| *k == name)
        .map(|(_, v)| v.trim().to_string())
        .filter(|v| !v.is_empty())
}
