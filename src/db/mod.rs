use redis::aio::ConnectionManager;
use sqlx::PgPool;

use crate::config::Settings;

#[derive(Clone)]
pub struct AppState {
    pub pool: PgPool,
    pub redis: ConnectionManager,
    pub settings: Settings,
}

pub async fn create_pool(database_url: &str) -> Result<PgPool, sqlx::Error> {
    sqlx::postgres::PgPoolOptions::new()
        .max_connections(10)
        .connect(database_url)
        .await
}

pub async fn init_db(pool: &PgPool) -> Result<(), sqlx::Error> {
    sqlx::query(
        r#"
        CREATE TABLE IF NOT EXISTS users (
            id UUID PRIMARY KEY DEFAULT gen_random_uuid(),
            name VARCHAR(255) NOT NULL,
            email VARCHAR(255) NOT NULL UNIQUE,
            age INTEGER,
            is_active BOOLEAN NOT NULL DEFAULT true,
            is_superuser BOOLEAN NOT NULL DEFAULT false,
            hashed_password VARCHAR(255) NOT NULL,
            created_at TIMESTAMPTZ NOT NULL DEFAULT NOW(),
            updated_at TIMESTAMPTZ NOT NULL DEFAULT NOW()
        )
        "#,
    )
    .execute(pool)
    .await?;

    sqlx::query(
        r#"
        CREATE TABLE IF NOT EXISTS tasks (
            id UUID PRIMARY KEY DEFAULT gen_random_uuid(),
            title VARCHAR(255) NOT NULL,
            description TEXT,
            priority INTEGER NOT NULL DEFAULT 1,
            completed BOOLEAN NOT NULL DEFAULT false,
            user_id UUID NOT NULL REFERENCES users(id) ON DELETE CASCADE,
            created_at TIMESTAMPTZ NOT NULL DEFAULT NOW(),
            updated_at TIMESTAMPTZ NOT NULL DEFAULT NOW()
        )
        "#,
    )
    .execute(pool)
    .await?;

    sqlx::query("CREATE INDEX IF NOT EXISTS idx_tasks_user_id ON tasks(user_id)")
        .execute(pool)
        .await?;

    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::models::{Task, User};

    // Runs against the Postgres service in CI; skipped when DATABASE_URL is unset.
    #[tokio::test]
    async fn schema_and_row_decoding() {
        let Ok(url) = std::env::var("DATABASE_URL") else {
            eprintln!("DATABASE_URL unset, skipping");
            return;
        };
        let pool = create_pool(&url).await.unwrap();
        init_db(&pool).await.unwrap();
        init_db(&pool).await.unwrap(); // idempotent

        let email = format!("{}@test.local", uuid::Uuid::new_v4());
        let user: User = sqlx::query_as(
            "INSERT INTO users (name, email, age, hashed_password) VALUES ($1, $2, $3, $4) RETURNING *",
        )
        .bind("Test")
        .bind(&email)
        .bind(Some(30))
        .bind("hash")
        .fetch_one(&pool)
        .await
        .unwrap();
        assert_eq!(user.email, email);
        assert_eq!(user.age, Some(30));
        assert!(user.is_active && !user.is_superuser);

        let task: Task = sqlx::query_as(
            "INSERT INTO tasks (title, description, user_id) VALUES ($1, $2, $3) RETURNING *",
        )
        .bind("t")
        .bind(None::<String>)
        .bind(user.id)
        .fetch_one(&pool)
        .await
        .unwrap();
        assert_eq!(task.user_id, user.id);
        assert_eq!(task.priority, 1);
        assert_eq!(task.description, None);

        sqlx::query("DELETE FROM users WHERE id = $1")
            .bind(user.id)
            .execute(&pool)
            .await
            .unwrap();
        let left: (i64,) = sqlx::query_as("SELECT COUNT(*) FROM tasks WHERE user_id = $1")
            .bind(user.id)
            .fetch_one(&pool)
            .await
            .unwrap();
        assert_eq!(left.0, 0, "tasks should cascade on user delete");
    }
}
