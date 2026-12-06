use axum::{
    extract::{Request, State},
    http::{header::AUTHORIZATION, HeaderMap, StatusCode},
    middleware::Next,
    response::{IntoResponse, Response},
    Json,
};
use chrono::{Duration, Utc};
use jsonwebtoken::{decode, encode, DecodingKey, EncodingKey, Header, Validation};
use redis::AsyncCommands;
use serde::{Deserialize, Serialize};
use serde_json::json;
use uuid::Uuid;

use crate::db::AppState;
use crate::models::{LoginRequest, RefreshRequest, TokenResponse, User, UserCreate};

#[derive(Debug, Serialize, Deserialize, Clone)]
pub struct Claims {
    pub sub: Uuid,
    pub email: String,
    pub exp: i64,
    pub iat: i64,
    pub token_type: String,
}

pub async fn register(
    State(state): State<AppState>,
    Json(user_data): Json<UserCreate>,
) -> impl IntoResponse {
    let existing: Option<(Uuid,)> = sqlx::query_as("SELECT id FROM users WHERE email = $1")
        .bind(&user_data.email)
        .fetch_optional(&state.pool)
        .await
        .map_err(|e| tracing::error!("DB error: {:?}", e))
        .ok()
        .flatten();

    if existing.is_some() {
        let response = (
            StatusCode::CONFLICT,
            Json(json!({"error": "User already exists"})),
        );
        return response.into_response();
    }

    let hashed_password = match bcrypt::hash(&user_data.password, bcrypt::DEFAULT_COST) {
        Ok(p) => p,
        Err(_) => {
            let response = (
                StatusCode::INTERNAL_SERVER_ERROR,
                Json(json!({"error": "Password hash failed"})),
            );
            return response.into_response();
        }
    };

    let user_row: Option<User> = sqlx::query_as(
        r#"
        INSERT INTO users (name, email, hashed_password, age)
        VALUES ($1, $2, $3, $4)
        RETURNING id, name, email, age, is_active, is_superuser, hashed_password, created_at, updated_at
        "#,
    )
    .bind(&user_data.name)
    .bind(&user_data.email)
    .bind(&hashed_password)
    .bind(user_data.age)
    .fetch_optional(&state.pool)
    .await
    .map_err(|e| tracing::error!("DB error: {:?}", e)).ok().flatten();

    let user_row = match user_row {
        Some(u) => u,
        None => {
            let response = (
                StatusCode::INTERNAL_SERVER_ERROR,
                Json(json!({"error": "Failed to create user"})),
            );
            return response.into_response();
        }
    };

    let mut conn = state.redis.clone();
    let _: Result<(), _> = conn.del::<_, ()>("users:list:*").await;

    let access_token = match create_access_token(
        user_row.id,
        &user_row.email,
        &state.settings.jwt_secret,
        state.settings.jwt_expiration_hours,
    ) {
        Ok(t) => t,
        Err(_) => {
            let response = (
                StatusCode::INTERNAL_SERVER_ERROR,
                Json(json!({"error": "Token generation failed"})),
            );
            return response.into_response();
        }
    };

    let refresh_token = match create_refresh_token(
        user_row.id,
        &user_row.email,
        &state.settings.jwt_secret,
        state.settings.jwt_refresh_expiration_days,
    ) {
        Ok(t) => t,
        Err(_) => {
            let response = (
                StatusCode::INTERNAL_SERVER_ERROR,
                Json(json!({"error": "Token generation failed"})),
            );
            return response.into_response();
        }
    };

    (
        StatusCode::CREATED,
        Json(TokenResponse {
            access_token,
            refresh_token,
            token_type: "bearer".to_string(),
        }),
    )
        .into_response()
}

#[axum::debug_handler]
pub async fn login(
    State(state): State<AppState>,
    Json(credentials): Json<LoginRequest>,
) -> impl IntoResponse {
    let user_row: Option<User> = sqlx::query_as("SELECT * FROM users WHERE email = $1")
        .bind(&credentials.email)
        .fetch_optional(&state.pool)
        .await
        .map_err(|e| tracing::error!("DB error: {:?}", e))
        .ok()
        .flatten();

    let user_row = match user_row {
        Some(u) => u,
        None => {
            let response = (
                StatusCode::UNAUTHORIZED,
                Json(json!({"error": "Invalid credentials"})),
            );
            return response.into_response();
        }
    };

    let valid = bcrypt::verify(&credentials.password, &user_row.hashed_password).unwrap_or(false);

    if !valid {
        let response = (
            StatusCode::UNAUTHORIZED,
            Json(json!({"error": "Invalid credentials"})),
        );
        return response.into_response();
    }

    let access_token = match create_access_token(
        user_row.id,
        &user_row.email,
        &state.settings.jwt_secret,
        state.settings.jwt_expiration_hours,
    ) {
        Ok(t) => t,
        Err(_) => {
            let response = (
                StatusCode::INTERNAL_SERVER_ERROR,
                Json(json!({"error": "Token generation failed"})),
            );
            return response.into_response();
        }
    };

    let refresh_token = match create_refresh_token(
        user_row.id,
        &user_row.email,
        &state.settings.jwt_secret,
        state.settings.jwt_refresh_expiration_days,
    ) {
        Ok(t) => t,
        Err(_) => {
            let response = (
                StatusCode::INTERNAL_SERVER_ERROR,
                Json(json!({"error": "Token generation failed"})),
            );
            return response.into_response();
        }
    };

    (
        StatusCode::OK,
        Json(TokenResponse {
            access_token,
            refresh_token,
            token_type: "bearer".to_string(),
        }),
    )
        .into_response()
}

#[axum::debug_handler]
pub async fn refresh(
    State(state): State<AppState>,
    Json(request): Json<RefreshRequest>,
) -> impl IntoResponse {
    let claims = match decode_token(&request.refresh_token, &state.settings.jwt_secret) {
        Ok(c) if c.token_type == "refresh" => c,
        _ => {
            let response = (
                StatusCode::UNAUTHORIZED,
                Json(json!({"error": "Invalid token"})),
            );
            return response.into_response();
        }
    };

    let access_token = match create_access_token(
        claims.sub,
        &claims.email,
        &state.settings.jwt_secret,
        state.settings.jwt_expiration_hours,
    ) {
        Ok(t) => t,
        Err(_) => {
            let response = (
                StatusCode::INTERNAL_SERVER_ERROR,
                Json(json!({"error": "Token generation failed"})),
            );
            return response.into_response();
        }
    };

    let refresh_token = match create_refresh_token(
        claims.sub,
        &claims.email,
        &state.settings.jwt_secret,
        state.settings.jwt_refresh_expiration_days,
    ) {
        Ok(t) => t,
        Err(_) => {
            let response = (
                StatusCode::INTERNAL_SERVER_ERROR,
                Json(json!({"error": "Token generation failed"})),
            );
            return response.into_response();
        }
    };

    (
        StatusCode::OK,
        Json(TokenResponse {
            access_token,
            refresh_token,
            token_type: "bearer".to_string(),
        }),
    )
        .into_response()
}

pub(crate) fn create_access_token(
    user_id: Uuid,
    email: &str,
    secret: &str,
    expiration_hours: i64,
) -> Result<String, jsonwebtoken::errors::Error> {
    let now = Utc::now();
    let exp = (now + Duration::hours(expiration_hours)).timestamp();
    let claims = Claims {
        sub: user_id,
        email: email.to_string(),
        exp,
        iat: now.timestamp(),
        token_type: "access".to_string(),
    };
    encode(
        &Header::default(),
        &claims,
        &EncodingKey::from_secret(secret.as_bytes()),
    )
}

pub(crate) fn create_refresh_token(
    user_id: Uuid,
    email: &str,
    secret: &str,
    expiration_days: i64,
) -> Result<String, jsonwebtoken::errors::Error> {
    let now = Utc::now();
    let exp = (now + Duration::days(expiration_days)).timestamp();
    let claims = Claims {
        sub: user_id,
        email: email.to_string(),
        exp,
        iat: now.timestamp(),
        token_type: "refresh".to_string(),
    };
    encode(
        &Header::default(),
        &claims,
        &EncodingKey::from_secret(secret.as_bytes()),
    )
}

pub fn decode_token(token: &str, secret: &str) -> Result<Claims, jsonwebtoken::errors::Error> {
    let token_data = decode::<Claims>(
        token,
        &DecodingKey::from_secret(secret.as_bytes()),
        &Validation::default(),
    )?;
    let claims = token_data.claims;
    if claims.exp < Utc::now().timestamp() {
        return Err(jsonwebtoken::errors::Error::from(
            jsonwebtoken::errors::ErrorKind::ExpiredSignature,
        ));
    }
    Ok(claims)
}

/// The caller's user id from a valid `Bearer` access token.
fn user_id_from_headers(headers: &HeaderMap, secret: &str) -> Option<Uuid> {
    let (scheme, token) = headers.get(AUTHORIZATION)?.to_str().ok()?.split_once(' ')?;
    if !scheme.eq_ignore_ascii_case("bearer") {
        return None;
    }
    let claims = decode_token(token, secret).ok()?;
    (claims.token_type == "access").then_some(claims.sub)
}

/// Rejects requests without a valid access token; passes the caller's id on as `Extension<Uuid>`.
pub async fn require_auth(State(secret): State<String>, mut req: Request, next: Next) -> Response {
    match user_id_from_headers(req.headers(), &secret) {
        Some(user_id) => {
            req.extensions_mut().insert(user_id);
            next.run(req).await
        }
        None => (
            StatusCode::UNAUTHORIZED,
            Json(json!({"error": "Missing or invalid access token"})),
        )
            .into_response(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn bearer(token: &str) -> HeaderMap {
        let mut h = HeaderMap::new();
        h.insert(AUTHORIZATION, format!("Bearer {token}").parse().unwrap());
        h
    }

    #[test]
    fn caller_comes_from_access_token() {
        let id = Uuid::new_v4();
        let access = create_access_token(id, "a@b.c", "s", 1).unwrap();
        let refresh = create_refresh_token(id, "a@b.c", "s", 1).unwrap();
        assert_eq!(user_id_from_headers(&bearer(&access), "s"), Some(id));
        assert_eq!(user_id_from_headers(&bearer(&access), "other"), None);
        assert_eq!(user_id_from_headers(&bearer(&refresh), "s"), None);
        assert_eq!(user_id_from_headers(&HeaderMap::new(), "s"), None);
        let mut lower = HeaderMap::new();
        lower.insert(AUTHORIZATION, format!("bearer {access}").parse().unwrap());
        assert_eq!(user_id_from_headers(&lower, "s"), Some(id));
    }

    #[test]
    fn token_round_trip() {
        let id = Uuid::new_v4();
        let token = create_access_token(id, "a@b.c", "secret", 1).unwrap();
        let claims = decode_token(&token, "secret").unwrap();
        assert_eq!(claims.sub, id);
        assert_eq!(claims.token_type, "access");
        assert!(decode_token(&token, "wrong").is_err());
    }

    #[tokio::test]
    async fn require_auth_guards_routes() {
        use axum::{body::Body, http::Request, routing::get, Extension, Router};
        use tower::ServiceExt;

        let app = Router::new()
            .route(
                "/",
                get(|Extension(id): Extension<Uuid>| async move { id.to_string() }),
            )
            .route_layer(axum::middleware::from_fn_with_state(
                "s".to_string(),
                require_auth,
            ));
        let call = |auth: Option<String>| {
            let app = app.clone();
            async move {
                let mut req = Request::builder().uri("/");
                if let Some(t) = auth {
                    req = req.header(AUTHORIZATION, format!("Bearer {t}"));
                }
                app.oneshot(req.body(Body::empty()).unwrap())
                    .await
                    .unwrap()
                    .status()
            }
        };
        let id = Uuid::new_v4();
        let access = create_access_token(id, "a@b.c", "s", 1).unwrap();
        let refresh = create_refresh_token(id, "a@b.c", "s", 1).unwrap();
        assert_eq!(call(Some(access)).await, StatusCode::OK);
        assert_eq!(call(Some(refresh)).await, StatusCode::UNAUTHORIZED);
        assert_eq!(call(None).await, StatusCode::UNAUTHORIZED);
    }
}
