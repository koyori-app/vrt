use axum::extract::DefaultBodyLimit;
use tower_http::limit::RequestBodyLimitLayer;
use utoipa_axum::router::OpenApiRouter;
use utoipa_axum::routes;

use crate::AppState;
use service::screenshots::MAX_UPLOAD_BYTES;

/// multipart のオーバーヘッド（境界・ヘッダ・metadata）ぶんの余裕。
const MULTIPART_OVERHEAD: usize = 64 * 1024;

/// 外部 runner のプロトコル（`/v1/runner/*`、`Bearer rnr_...` 専用）。
pub fn routes() -> OpenApiRouter<AppState> {
    // スクリーンショットだけ 25MB まで受ける（CI のアップロードと同じ 2 段構え）。
    let screenshots = OpenApiRouter::<AppState>::new()
        .routes(routes!(crate::handlers::runners::upload_screenshot))
        .layer(DefaultBodyLimit::max(MAX_UPLOAD_BYTES + MULTIPART_OVERHEAD))
        .layer(RequestBodyLimitLayer::new(
            MAX_UPLOAD_BYTES + MULTIPART_OVERHEAD,
        ));

    OpenApiRouter::<AppState>::new()
        .routes(routes!(crate::handlers::runners::register))
        .routes(routes!(crate::handlers::runners::poll))
        .routes(routes!(crate::handlers::runners::heartbeat))
        .routes(routes!(crate::handlers::runners::download_storybook))
        .routes(routes!(crate::handlers::runners::append_logs))
        .routes(routes!(crate::handlers::runners::reuse_screenshot))
        .routes(routes!(crate::handlers::runners::complete_job))
        .routes(routes!(crate::handlers::runners::fail_job))
        .merge(screenshots)
}
