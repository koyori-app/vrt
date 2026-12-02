//! ログイン中ユーザー自身のプロフィール操作。

use chrono::Utc;
use sea_orm::{
    ActiveModelTrait, ActiveValue::Set, ColumnTrait, ConnectionTrait, EntityTrait, QueryFilter,
    prelude::Uuid,
};

use common::error::AppError;
use common::settings::ServiceAdmin;
use entity::{oauth_connections, users};

/// ユーザーを引く。存在しなければ [`AppError::NotFound`]。
pub async fn get_user<C: ConnectionTrait>(db: &C, user_id: Uuid) -> Result<users::Model, AppError> {
    users::Entity::find_by_id(user_id)
        .one(db)
        .await?
        .ok_or(AppError::NotFound)
}

/// サービス管理者（`ADMIN_USERS`）か。OAuth 連携の不変 ID かユーザー UUID で照合する。
pub async fn is_service_admin<C: ConnectionTrait>(
    db: &C,
    settings: &common::settings::Settings,
    user_id: Uuid,
) -> Result<bool, AppError> {
    let admins = settings.service_admins().map_err(AppError::Internal)?;
    if admins.contains(&ServiceAdmin::User(user_id)) {
        return Ok(true);
    }
    if !admins
        .iter()
        .any(|admin| matches!(admin, ServiceAdmin::Connection { .. }))
    {
        return Ok(false);
    }
    let connections = oauth_connections::Entity::find()
        .filter(oauth_connections::Column::UserId.eq(user_id))
        .all(db)
        .await?;
    Ok(connections.into_iter().any(|connection| {
        admins.contains(&ServiceAdmin::Connection {
            provider: connection.provider,
            provider_user_id: connection.provider_user_id,
        })
    }))
}

/// 表示言語を差し替える。
///
/// `language` に `None` を渡すと未設定へ戻る——画面はブラウザの言語に従う。
/// 呼び出し側で対応言語かどうかは検証済み（payload の enum が担う）。
pub async fn set_language<C: ConnectionTrait>(
    db: &C,
    user: users::Model,
    language: Option<String>,
) -> Result<users::Model, AppError> {
    let mut active: users::ActiveModel = user.into();
    active.language = Set(language);
    active.updated_at = Set(Utc::now().into());
    Ok(active.update(db).await?)
}
