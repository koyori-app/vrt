//! 外部 HTTP runner の登録・認証・失効。
//!
//! `tenant_id` が `None` の runner はサービス全体で共有し、`Some` の runner は
//! そのテナントのビルドだけを処理する。トークンは平文を保存せず、PAT と同じ
//! `HMAC-SHA256(PERSONAL_TOKEN_SECRET, token)` だけを持つ。

use std::time::Duration;

use base64::Engine;
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use chrono::Utc;
use rand::Rng;
use sea_orm::{
    ActiveModelTrait, ActiveValue::Set, ColumnTrait, ConnectionTrait, DatabaseConnection,
    DbBackend, EntityTrait, FromQueryResult, PaginatorTrait, QueryFilter, Statement, prelude::Uuid,
};

use common::error::AppError;
use entity::render_runners;

use crate::auth::{create_personal_token_hash, token_last_four};

/// runner トークンの接頭辞。PAT（`pat_`）と取り違えないための目印。
pub const RUNNER_TOKEN_PREFIX: &str = "rnr_";

/// `rnr_<base64url>` 形式のトークンと、DB に保存する HMAC ハッシュを返す。
pub fn generate_runner_token(secret: &str) -> Result<(String, String), AppError> {
    let mut buf = [0u8; 32];
    rand::rng().fill_bytes(&mut buf);
    let token = format!("{RUNNER_TOKEN_PREFIX}{}", URL_SAFE_NO_PAD.encode(buf));
    let hash = create_personal_token_hash(&token, secret)
        .map_err(|e| AppError::Internal(anyhow::anyhow!("hash runner token: {e}")))?;
    Ok((token, hash))
}

/// Bearer トークンを検証し、未失効の runner を返す。`rnr_` 以外は認めない。
pub async fn authenticate_runner_token(
    db: &DatabaseConnection,
    secret: &str,
    token: &str,
) -> Result<render_runners::Model, AppError> {
    if !token.starts_with(RUNNER_TOKEN_PREFIX) {
        return Err(AppError::Unauthorized);
    }
    let hash = create_personal_token_hash(token, secret)
        .map_err(|e| AppError::Internal(anyhow::anyhow!("hash runner token: {e}")))?;
    let runner = render_runners::Entity::find()
        .filter(render_runners::Column::TokenHash.eq(hash))
        .one(db)
        .await?
        .ok_or(AppError::Unauthorized)?;
    if runner.revoked {
        return Err(AppError::Unauthorized);
    }
    Ok(runner)
}

/// runner を作成し、`(行, 平文トークン)` を返す。
pub async fn create_runner(
    db: &DatabaseConnection,
    secret: &str,
    tenant_id: Option<Uuid>,
    created_by: Option<Uuid>,
    name: &str,
) -> Result<(render_runners::Model, String), AppError> {
    let name = name.trim();
    if name.is_empty() || name.chars().count() > 100 {
        return Err(AppError::BadRequestDetail(
            "runner name must be 1-100 characters".into(),
        ));
    }
    let (token, token_hash) = generate_runner_token(secret)?;
    let model = render_runners::ActiveModel {
        id: Set(Uuid::new_v4()),
        tenant_id: Set(tenant_id),
        name: Set(name.to_string()),
        token_hash: Set(token_hash),
        token_last_four: Set(token_last_four(&token)),
        revoked: Set(false),
        revoked_at: Set(None),
        created_by: Set(created_by),
        last_seen_at: Set(None),
        created_at: Set(Utc::now().fixed_offset()),
    }
    .insert(db)
    .await?;
    Ok((model, token))
}

/// 一覧の 1 行（DB の `NOW()` で判定した稼働状態付き）。
#[derive(Debug, Clone)]
pub struct RunnerWithStatus {
    pub runner: render_runners::Model,
    pub online: bool,
}

#[derive(FromQueryResult)]
struct OnlineRow {
    id: Uuid,
    online: bool,
}

/// スコープ内の runner 一覧（作成の新しい順）。`None` はサービス共有だけを返す。
///
/// `online` はアプリ側の時計ではなく DB の `NOW() - last_seen_at <= stale_after` で
/// 決める（コンテナと DB の時計のずれで誤判定しない）。
pub async fn list_runners(
    db: &DatabaseConnection,
    tenant_id: Option<Uuid>,
    stale_after: Duration,
) -> Result<Vec<RunnerWithStatus>, AppError> {
    let (scope_sql, values): (&str, Vec<sea_orm::Value>) = match tenant_id {
        Some(id) => (
            "tenant_id = $2",
            vec![stale_after.as_secs_f64().into(), id.into()],
        ),
        None => ("tenant_id IS NULL", vec![stale_after.as_secs_f64().into()]),
    };
    let flags = OnlineRow::find_by_statement(Statement::from_sql_and_values(
        DbBackend::Postgres,
        format!(
            "SELECT id, COALESCE(NOT revoked \
                 AND EXTRACT(EPOCH FROM (NOW() - last_seen_at)) <= $1, FALSE) AS online \
             FROM render_runners WHERE {scope_sql}"
        ),
        values,
    ))
    .all(db)
    .await?;

    let mut query = render_runners::Entity::find();
    query = match tenant_id {
        Some(id) => query.filter(render_runners::Column::TenantId.eq(id)),
        None => query.filter(render_runners::Column::TenantId.is_null()),
    };
    let mut runners = query.all(db).await?;
    runners.sort_by_key(|runner| std::cmp::Reverse(runner.created_at));

    Ok(runners
        .into_iter()
        .map(|runner| {
            let online = flags.iter().any(|flag| flag.id == runner.id && flag.online);
            RunnerWithStatus { runner, online }
        })
        .collect())
}

/// スコープ内の runner を失効させる。スコープ外（共有⇔専属・他テナント）は `NotFound`。
///
/// 既に失効済みでも成功する（並行 DELETE を冪等にする）。
pub async fn revoke_runner<C: ConnectionTrait>(
    db: &C,
    tenant_id: Option<Uuid>,
    runner_id: Uuid,
) -> Result<render_runners::Model, AppError> {
    let runner = render_runners::Entity::find_by_id(runner_id)
        .one(db)
        .await?
        .ok_or(AppError::NotFound)?;
    if runner.tenant_id != tenant_id {
        return Err(AppError::NotFound);
    }
    render_runners::Entity::update_many()
        .col_expr(
            render_runners::Column::Revoked,
            sea_orm::sea_query::Expr::value(true),
        )
        .col_expr(
            render_runners::Column::RevokedAt,
            sea_orm::sea_query::Expr::cust("COALESCE(revoked_at, NOW())"),
        )
        .filter(render_runners::Column::Id.eq(runner_id))
        .exec(db)
        .await?;
    Ok(runner)
}

/// このテナントのビルドを処理できる未失効の runner（共有または専属）があるか。
pub async fn has_active_runner_for_tenant<C: ConnectionTrait>(
    db: &C,
    tenant_id: Uuid,
) -> Result<bool, AppError> {
    Ok(render_runners::Entity::find()
        .filter(render_runners::Column::Revoked.eq(false))
        .filter(
            sea_orm::Condition::any()
                .add(render_runners::Column::TenantId.is_null())
                .add(render_runners::Column::TenantId.eq(tenant_id)),
        )
        .count(db)
        .await?
        > 0)
}

/// 未失効の runner が 1 台でも登録されているか。
pub async fn has_any_active_runner<C: ConnectionTrait>(db: &C) -> Result<bool, AppError> {
    Ok(render_runners::Entity::find()
        .filter(render_runners::Column::Revoked.eq(false))
        .count(db)
        .await?
        > 0)
}

/// 最終心拍の時刻を DB の `NOW()` で更新する。
pub async fn touch_runner_last_seen<C: ConnectionTrait>(
    db: &C,
    runner_id: Uuid,
) -> Result<(), AppError> {
    render_runners::Entity::update_many()
        .col_expr(
            render_runners::Column::LastSeenAt,
            sea_orm::sea_query::Expr::cust("NOW()"),
        )
        .filter(render_runners::Column::Id.eq(runner_id))
        .exec(db)
        .await?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn runner_tokens_carry_the_prefix_and_differ_from_their_hash() {
        let secret = "s".repeat(32);
        let (token, hash) = generate_runner_token(&secret).unwrap();
        assert!(token.starts_with(RUNNER_TOKEN_PREFIX));
        assert_ne!(token, hash);
        let (other, _) = generate_runner_token(&secret).unwrap();
        assert_ne!(token, other);
    }
}
