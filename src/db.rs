//! Database access: sqlx pool, embedded migrations, admin bootstrap.
//! Identifiers are written verbatim (upstream `blombooru_*` schema, §1.1 of PLAN.md).

use crate::config::{DbConfig, Settings};
use anyhow::Context;
use sqlx::postgres::{PgConnectOptions, PgPoolOptions};
use sqlx::PgPool;
use std::time::Duration;

pub fn connect_options(db: &DbConfig) -> PgConnectOptions {
    PgConnectOptions::new()
        .host(&db.host)
        .port(db.port)
        .username(&db.user)
        .password(&db.password)
        .database(&db.name)
}

pub async fn connect(db: &DbConfig) -> anyhow::Result<PgPool> {
    PgPoolOptions::new()
        .max_connections(20)
        .acquire_timeout(Duration::from_secs(10))
        .connect_with(connect_options(db))
        .await
        .context("connect to PostgreSQL")
}

pub async fn connect_from_settings(settings: &Settings) -> anyhow::Result<PgPool> {
    connect(&settings.database()).await
}

pub async fn run_migrations(pool: &PgPool) -> anyhow::Result<()> {
    sqlx::migrate!("./migrations")
        .run(pool)
        .await
        .context("run migrations")?;
    Ok(())
}

pub async fn count_users(pool: &PgPool) -> anyhow::Result<i64> {
    let count: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM blombooru_users")
        .fetch_one(pool)
        .await
        .context("count users")?;
    Ok(count)
}

pub async fn create_admin(pool: &PgPool, username: &str, password: &str) -> anyhow::Result<()> {
    let hash = crate::auth::hash_password(password);
    sqlx::query("INSERT INTO blombooru_users (username, password_hash) VALUES ($1, $2)")
        .bind(username)
        .bind(hash)
        .execute(pool)
        .await
        .context("create admin user")?;
    Ok(())
}

pub async fn find_user_password_hash(
    pool: &PgPool,
    username: &str,
) -> anyhow::Result<Option<String>> {
    let row: Option<(String,)> =
        sqlx::query_as("SELECT password_hash FROM blombooru_users WHERE username = $1")
            .bind(username)
            .fetch_optional(pool)
            .await
            .context("find user")?;
    Ok(row.map(|(h,)| h))
}

/// Boot helper: connect (if possible), migrate, and — on a fresh empty
/// database with `BLOMBOORU_ADMIN_*` set — create the admin and mark
/// onboarding complete. Returns the pool when a database is available.
pub async fn init(settings: &mut Settings) -> Option<PgPool> {
    let pool = match connect_from_settings(settings).await {
        Ok(p) => p,
        Err(e) => {
            tracing::warn!(
                "database not available yet ({:?}); serving onboarding mode",
                e
            );
            return None;
        }
    };
    if let Err(e) = run_migrations(&pool).await {
        tracing::error!("migrations failed: {:?}", e);
        return Some(pool);
    }
    match count_users(&pool).await {
        Ok(0) => {
            let user = std::env::var("BLOMBOORU_ADMIN_USERNAME").unwrap_or_default();
            let pass = std::env::var("BLOMBOORU_ADMIN_PASSWORD").unwrap_or_default();
            if !user.is_empty() && !pass.is_empty() {
                match create_admin(&pool, &user, &pass).await {
                    Ok(()) => {
                        tracing::info!("created admin user '{}' from environment", user);
                        let db_json = settings.database().to_json();
                        let redis_json = settings.redis_config();
                        settings.save_settings(serde_json::json!({
                            "database": db_json,
                            "redis": redis_json,
                            "first_run": false,
                        }));
                    }
                    Err(e) => tracing::error!("failed to create admin from env: {}", e),
                }
            } else {
                tracing::info!("empty database; complete onboarding to create the admin account");
            }
        }
        Ok(_) => {}
        Err(e) => tracing::warn!("could not count users: {}", e),
    }
    Some(pool)
}
