use utoipa_axum::router::OpenApiRouter;
use utoipa_axum::routes;

use crate::AppState;

/// サービス共有 runner の管理（`/v1/runners`）。
pub fn routes() -> OpenApiRouter<AppState> {
    OpenApiRouter::<AppState>::new()
        .routes(routes!(
            crate::handlers::runners::list_service_runners,
            crate::handlers::runners::create_service_runner
        ))
        .routes(routes!(crate::handlers::runners::revoke_service_runner))
}
