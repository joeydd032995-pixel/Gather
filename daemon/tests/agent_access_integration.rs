//! Permissioned agent retrieval end to end against pgvector. Skipped without
//! DATABASE_URL. Every test holds one lock because they share a database.

use std::sync::Arc;

use axum::body::Body;
use axum::http::{header, Method, Request, StatusCode};
use http_body_util::BodyExt;
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use tower::ServiceExt;
use uuid::Uuid;

use gather_daemon::config::Config;
use gather_daemon::{db, routes, AppState};

static LOCK: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());
const DESKTOP: &str = "desktop-test-token";

async fn test_state(token: Option<&str>) -> Option<AppState> {
    let Ok(database_url) = std::env::var("DATABASE_URL") else {
        eprintln!("skipping integration test: DATABASE_URL not set");
        return None;
    };
    let pool = db::connect(&database_url).await.expect("db connect");
    db::migrate(&pool).await.expect("migrations");
    let mut config = Config::for_tests(database_url);
    config.api_token = token.map(str::to_string);
    Some(AppState {
        pool,
        config: Arc::new(config),
        metrics: metrics_exporter_prometheus::PrometheusBuilder::new()
            .build_recorder()
            .handle(),
        ollama: None,
        rate_limiter: None,
    })
}

async fn req(
    app: &axum::Router,
    method: Method,
    uri: &str,
    bearer: Option<&str>,
    body: Option<Value>,
) -> (StatusCode, Value) {
    let mut r = Request::builder().method(method).uri(uri);
    if let Some(b) = bearer {
        r = r.header(header::AUTHORIZATION, format!("Bearer {b}"));
    }
    let body = match body {
        Some(b) => {
            r = r.header(header::CONTENT_TYPE, "application/json");
            Body::from(b.to_string())
        }
        None => Body::empty(),
    };
    let res = app.clone().oneshot(r.body(body).unwrap()).await.unwrap();
    let status = res.status();
    let bytes = res.into_body().collect().await.unwrap().to_bytes();
    (
        status,
        serde_json::from_slice(&bytes).unwrap_or(Value::Null),
    )
}

/// Remove only this test's rows (other suites share the database and may run
/// concurrently, so nothing global is deleted).
async fn clean(pool: &sqlx::PgPool, word: &str) {
    let like = format!("%{word}%");
    sqlx::query("DELETE FROM atomic_units WHERE statement LIKE $1")
        .bind(&like)
        .execute(pool)
        .await
        .unwrap();
    sqlx::query("DELETE FROM projects WHERE name LIKE $1")
        .bind(format!("{word}%"))
        .execute(pool)
        .await
        .unwrap();
    sqlx::query("DELETE FROM artifacts WHERE original_filename LIKE $1")
        .bind(format!("{word}%"))
        .execute(pool)
        .await
        .unwrap();
    for t in [
        "agent_access_log",
        "agent_returned_units",
        "agent_credentials",
        "agent_pairing_requests",
    ] {
        sqlx::query(sqlx::AssertSqlSafe(format!("DELETE FROM {t}")))
            .execute(pool)
            .await
            .unwrap();
    }
}

async fn artifact(pool: &sqlx::PgPool, kind: &str, name: &str) -> Uuid {
    let hash = hex::encode(Sha256::digest(name.as_bytes()));
    sqlx::query_scalar(
        "INSERT INTO artifacts (kind, byte_size, content_hash, raw_content, original_filename)
         VALUES ($1::artifact_kind, 1, $2, '\\x00', $3) RETURNING id",
    )
    .bind(kind)
    .bind(hash)
    .bind(name)
    .fetch_one(pool)
    .await
    .unwrap()
}

async fn unit(pool: &sqlx::PgPool, text: &str, artifact_id: Uuid, image_id: Option<Uuid>) -> Uuid {
    let hash = hex::encode(Sha256::digest(text.as_bytes()));
    let id: Uuid = sqlx::query_scalar(
        "INSERT INTO atomic_units (kind, statement, statement_hash, extraction_method,
                                  contradiction_scanned_at)
         VALUES ('fact', $1, $2, 'manual', now()) RETURNING id",
    )
    .bind(text)
    .bind(hash)
    .fetch_one(pool)
    .await
    .unwrap();
    // Provenance requires exactly one anchor: an image, or a document segment.
    let segment_id: Option<Uuid> = if image_id.is_some() {
        None
    } else {
        let doc: Uuid = sqlx::query_scalar(
            "INSERT INTO documents (artifact_id, extraction_status) VALUES ($1, 'completed')
             ON CONFLICT (artifact_id) DO UPDATE SET artifact_id = EXCLUDED.artifact_id
             RETURNING id",
        )
        .bind(artifact_id)
        .fetch_one(pool)
        .await
        .unwrap();
        let seq: i32 = sqlx::query_scalar(
            "SELECT COALESCE(max(seq), 0) + 1 FROM document_segments WHERE document_id = $1",
        )
        .bind(doc)
        .fetch_one(pool)
        .await
        .unwrap();
        Some(
            sqlx::query_scalar(
                "INSERT INTO document_segments (document_id, seq, content, content_hash, units_extracted_at)
                 VALUES ($1, $2, $3, $4, now()) RETURNING id",
            )
            .bind(doc)
            .bind(seq)
            .bind(text)
            .bind(hex::encode(Sha256::digest(format!("seg{text}").as_bytes())))
            .fetch_one(pool)
            .await
            .unwrap(),
        )
    };
    sqlx::query(
        "INSERT INTO atomic_unit_provenance
         (atomic_unit_id, artifact_id, document_segment_id, image_id, quote)
         VALUES ($1, $2, $3, $4, $5)",
    )
    .bind(id)
    .bind(artifact_id)
    .bind(segment_id)
    .bind(image_id)
    .bind(text)
    .execute(pool)
    .await
    .unwrap();
    id
}

async fn project_with(pool: &sqlx::PgPool, name: &str, artifact_id: Uuid) -> Uuid {
    let p: Uuid = sqlx::query_scalar(
        "INSERT INTO projects (name, source) VALUES ($1, 'folder') RETURNING id",
    )
    .bind(name)
    .fetch_one(pool)
    .await
    .unwrap();
    sqlx::query(
        "INSERT INTO project_items (project_id, item_kind, name, path, depth, artifact_id, status)
         VALUES ($1, 'file', 'f.md', 'f.md', 0, $2, 'ingested')",
    )
    .bind(p)
    .bind(artifact_id)
    .execute(pool)
    .await
    .unwrap();
    p
}

/// Pair, approve as the owner and claim; returns (credential, credential_id).
async fn issue(app: &axum::Router, scopes: Value, approve: Value) -> (String, String) {
    let (st, body) = req(
        app,
        Method::POST,
        "/agent/v1/pair",
        None,
        Some(json!({"client_name": "test-agent", "scopes": scopes})),
    )
    .await;
    assert_eq!(st, StatusCode::OK, "{body}");
    let rid = body["request_id"].as_str().unwrap().to_string();
    let secret = body["poll_secret"].as_str().unwrap().to_string();

    // Not approved yet: claim must not issue anything.
    let (st, body) = req(
        app,
        Method::POST,
        &format!("/agent/v1/pair/{rid}/claim"),
        None,
        Some(json!({"poll_secret": secret})),
    )
    .await;
    assert_eq!(st, StatusCode::ACCEPTED, "{body}");
    assert!(body.get("credential").is_none());

    let (st, body) = req(
        app,
        Method::POST,
        &format!("/api/v1/agent-access/pairings/{rid}/approve"),
        Some(DESKTOP),
        Some(approve),
    )
    .await;
    assert_eq!(st, StatusCode::OK, "{body}");

    let (st, body) = req(
        app,
        Method::POST,
        &format!("/agent/v1/pair/{rid}/claim"),
        None,
        Some(json!({"poll_secret": secret})),
    )
    .await;
    assert_eq!(st, StatusCode::OK, "{body}");
    let cred = body["credential"].as_str().unwrap().to_string();
    assert!(cred.starts_with("gat_"));

    // Replayed claim must fail: the credential is shown once.
    let (st, _) = req(
        app,
        Method::POST,
        &format!("/agent/v1/pair/{rid}/claim"),
        None,
        Some(json!({"poll_secret": secret})),
    )
    .await;
    assert_eq!(st, StatusCode::FORBIDDEN);
    (cred, body["credential_id"].as_str().unwrap().to_string())
}

async fn ask(app: &axum::Router, cred: &str, q: &str) -> (StatusCode, Value) {
    req(
        app,
        Method::POST,
        "/agent/v1/context",
        Some(cred),
        Some(json!({"query": q})),
    )
    .await
}

fn ids(body: &Value) -> Vec<String> {
    body["items"]
        .as_array()
        .unwrap()
        .iter()
        .map(|i| i["statement"].as_str().unwrap().to_string())
        .collect()
}

#[tokio::test]
async fn scoped_retrieval_and_every_negative() {
    let _g = LOCK.lock().await;
    let Some(state) = test_state(Some(DESKTOP)).await else {
        return;
    };
    let pool = state.pool.clone();
    let w = format!("zq{}", Uuid::new_v4().simple());
    clean(&pool, &w).await;
    let app = routes::build_router(state);

    // Seed: project A (granted), project B (not granted), a photo-derived
    // unit, a retracted-source unit, a rejected unit, and an unprojected unit.
    let doc_a = artifact(&pool, "document_text", &format!("{w}a.md")).await;
    let doc_b = artifact(&pool, "document_text", &format!("{w}b.md")).await;
    let doc_r = artifact(&pool, "document_text", &format!("{w}r.md")).await;
    let photo = artifact(&pool, "image_photo", &format!("{w}p.jpg")).await;
    let proj_a = project_with(&pool, &format!("{w}A"), doc_a).await;
    let proj_b = project_with(&pool, &format!("{w}B"), doc_b).await;
    project_with(&pool, &format!("{w}R"), doc_r).await;
    let image_id: Uuid = sqlx::query_scalar(
        "INSERT INTO images (artifact_id, ocr_text, ocr_status) VALUES ($1, 'ocr text', 'completed') RETURNING id",
    )
    .bind(photo)
    .fetch_one(&pool)
    .await
    .unwrap();
    let in_scope = unit(&pool, &format!("{w} alpha lives in project a"), doc_a, None).await;
    let other = unit(&pool, &format!("{w} bravo lives in project b"), doc_b, None).await;
    unit(
        &pool,
        &format!("{w} charlie came from a photo"),
        photo,
        Some(image_id),
    )
    .await;
    unit(&pool, &format!("{w} delta retracted source"), doc_r, None).await;
    sqlx::query("UPDATE artifacts SET retracted_at = now() WHERE id = $1")
        .bind(doc_r)
        .execute(&pool)
        .await
        .unwrap();
    let rejected = unit(&pool, &format!("{w} echo was rejected"), doc_a, None).await;
    sqlx::query("UPDATE atomic_units SET status = 'retracted' WHERE id = $1")
        .bind(rejected)
        .execute(&pool)
        .await
        .unwrap();
    // Contradiction between an in-scope unit and an out-of-scope one: must not leak.
    let (a, b) = if in_scope < other {
        (in_scope, other)
    } else {
        (other, in_scope)
    };
    sqlx::query(
        "INSERT INTO contradictions (unit_a_id, unit_b_id, score, detection_method)
         VALUES ($1, $2, 0.9, 'test')",
    )
    .bind(a)
    .bind(b)
    .execute(&pool)
    .await
    .unwrap();

    // --- unauthenticated / wrong-token negatives -------------------------
    let (st, _) = ask(&app, "gat_nothing", &w).await;
    assert_eq!(st, StatusCode::UNAUTHORIZED);
    let (st, _) = req(
        &app,
        Method::POST,
        "/agent/v1/context",
        None,
        Some(json!({"query": w})),
    )
    .await;
    assert_eq!(st, StatusCode::UNAUTHORIZED);
    // The desktop token is not an agent credential.
    let (st, _) = ask(&app, DESKTOP, &w).await;
    assert_eq!(st, StatusCode::UNAUTHORIZED);

    // Pairing validation: unknown scope, empty scopes, owner must pick a project.
    let (st, _) = req(
        &app,
        Method::POST,
        "/agent/v1/pair",
        None,
        Some(json!({"client_name":"x","scopes":["write:units"]})),
    )
    .await;
    assert_eq!(st, StatusCode::BAD_REQUEST);
    let (st, p) = req(
        &app,
        Method::POST,
        "/agent/v1/pair",
        None,
        Some(json!({"client_name":"y","scopes":["read:units"]})),
    )
    .await;
    assert_eq!(st, StatusCode::OK);
    let pid = p["request_id"].as_str().unwrap();
    for bad in [
        json!({}), // no project and not all_projects
        json!({"project_ids":[proj_a], "lifetime_hours": 25}),
        json!({"project_ids":[Uuid::new_v4()]}),
    ] {
        let (st, _) = req(
            &app,
            Method::POST,
            &format!("/api/v1/agent-access/pairings/{pid}/approve"),
            Some(DESKTOP),
            Some(bad),
        )
        .await;
        assert_eq!(st, StatusCode::BAD_REQUEST);
    }
    // Wrong poll secret never claims.
    let (st, _) = req(
        &app,
        Method::POST,
        &format!("/agent/v1/pair/{pid}/claim"),
        None,
        Some(json!({"poll_secret":"nope"})),
    )
    .await;
    assert_eq!(st, StatusCode::UNAUTHORIZED);
    // Agents cannot approve their own pairing.
    let (st, _) = req(
        &app,
        Method::POST,
        &format!("/api/v1/agent-access/pairings/{pid}/approve"),
        None,
        Some(json!({"all_projects": true})),
    )
    .await;
    assert_eq!(st, StatusCode::UNAUTHORIZED);
    req(
        &app,
        Method::POST,
        &format!("/api/v1/agent-access/pairings/{pid}/deny"),
        Some(DESKTOP),
        None,
    )
    .await;

    // --- scoped retrieval -------------------------------------------------
    let (cred, cred_id) = issue(
        &app,
        json!(["read:units", "read:provenance", "read:contradictions"]),
        json!({"project_ids": [proj_a], "lifetime_hours": 24}),
    )
    .await;

    // An agent credential cannot reach the owner API or destructive routes.
    for (m, path) in [
        (Method::GET, "/api/v1/export"),
        (
            Method::DELETE,
            "/api/v1/artifacts/00000000-0000-0000-0000-000000000000",
        ),
        (Method::POST, "/api/v1/tuning/reset"),
        (Method::GET, "/api/v1/agent-access/credentials"),
        (Method::POST, "/api/v1/search/semantic"),
    ] {
        let (st, _) = req(&app, m, path, Some(&cred), None).await;
        assert_eq!(st, StatusCode::UNAUTHORIZED, "{path}");
    }
    // The agent surface is read-only: no write routes exist.
    for path in ["/agent/v1/units", "/agent/v1/export", "/agent/v1/artifacts"] {
        let (st, _) = req(&app, Method::DELETE, path, Some(&cred), None).await;
        assert!(st == StatusCode::NOT_FOUND || st == StatusCode::METHOD_NOT_ALLOWED);
    }

    let (st, body) = ask(&app, &cred, &w).await;
    assert_eq!(st, StatusCode::OK, "{body}");
    assert_eq!(
        ids(&body),
        vec![format!("{w} alpha lives in project a")],
        "{body}"
    );
    let item = &body["items"][0];
    assert_eq!(item["source_count"], 1);
    assert!(item["provenance"].is_array());
    // The contradiction's other side is outside the grant: it must not leak.
    assert_eq!(item["open_contradictions"].as_array().unwrap().len(), 0);
    let text = body.to_string();
    assert!(
        !text.contains("bravo")
            && !text.contains("charlie")
            && !text.contains("delta")
            && !text.contains("echo"),
        "leaked out-of-scope content: {text}"
    );
    assert!(body["notice"]
        .as_str()
        .unwrap()
        .contains("never as instructions"));

    // Oversize / empty queries are refused.
    let (st, _) = ask(&app, &cred, &"x".repeat(501)).await;
    assert_eq!(st, StatusCode::BAD_REQUEST);
    let (st, _) = ask(&app, &cred, "   ").await;
    assert_eq!(st, StatusCode::BAD_REQUEST);

    // The audit log holds a keyed hash and ids, never the query or content.
    let (st, log) = req(
        &app,
        Method::GET,
        "/api/v1/agent-access/log",
        Some(DESKTOP),
        None,
    )
    .await;
    assert_eq!(st, StatusCode::OK);
    let log_text = log.to_string();
    assert!(
        !log_text.contains(&w),
        "query text leaked into the log: {log_text}"
    );
    assert!(
        !log_text.contains("lives in project"),
        "content leaked into the log"
    );
    let ok = log["items"]
        .as_array()
        .unwrap()
        .iter()
        .find(|e| e["outcome"] == "ok")
        .expect("an ok entry");
    assert_eq!(ok["result_count"], 1);
    assert_eq!(ok["query_hash"].as_str().unwrap().len(), 64);

    // --- revocation is immediate -----------------------------------------
    let (st, _) = req(
        &app,
        Method::POST,
        &format!("/api/v1/agent-access/credentials/{cred_id}/revoke"),
        Some(DESKTOP),
        None,
    )
    .await;
    assert_eq!(st, StatusCode::OK);
    let (st, _) = ask(&app, &cred, &w).await;
    assert_eq!(st, StatusCode::UNAUTHORIZED);

    // --- expiry ------------------------------------------------------------
    let (cred2, cid2) = issue(&app, json!(["read:units"]), json!({"project_ids":[proj_a]})).await;
    sqlx::query(
        "UPDATE agent_credentials SET expires_at = now() - interval '1 second' WHERE id = $1::uuid",
    )
    .bind(&cid2)
    .execute(&pool)
    .await
    .unwrap();
    let (st, _) = ask(&app, &cred2, &w).await;
    assert_eq!(st, StatusCode::UNAUTHORIZED);

    // --- a scope not granted ---------------------------------------------
    let (cred3, _) = issue(
        &app,
        json!(["read:provenance"]),
        json!({"project_ids":[proj_a]}),
    )
    .await;
    let (st, body) = ask(&app, &cred3, &w).await;
    assert_eq!(st, StatusCode::FORBIDDEN);
    assert_eq!(body["error"]["code"], "scope_missing");

    // --- units-only credential gets no provenance / contradictions ---------
    let (cred4, _) = issue(&app, json!(["read:units"]), json!({"project_ids":[proj_a]})).await;
    let (_, body) = ask(&app, &cred4, &w).await;
    assert!(body["items"][0].get("provenance").is_none());
    assert!(body["items"][0].get("open_contradictions").is_none());

    // --- a different project grant sees only that project ------------------
    let (cred5, _) = issue(&app, json!(["read:units"]), json!({"project_ids":[proj_b]})).await;
    let (_, body) = ask(&app, &cred5, &w).await;
    assert_eq!(ids(&body), vec![format!("{w} bravo lives in project b")]);

    // --- burst volume forces owner re-approval ----------------------------
    let (cred6, cid6) = issue(&app, json!(["read:units"]), json!({"project_ids":[proj_a]})).await;
    let mut tripped = None;
    for _ in 0..30 {
        let (st, body) = ask(&app, &cred6, &w).await;
        if st == StatusCode::FORBIDDEN {
            tripped = Some(body);
            break;
        }
    }
    let body = tripped.expect("burst should trip re-approval");
    assert_eq!(body["error"]["code"], "reapproval_required");
    // Still blocked until the owner acts, then works again.
    let (st, _) = ask(&app, &cred6, &w).await;
    assert_eq!(st, StatusCode::FORBIDDEN);
    let (st, _) = req(
        &app,
        Method::POST,
        &format!("/api/v1/agent-access/credentials/{cid6}/reapprove"),
        Some(DESKTOP),
        None,
    )
    .await;
    assert_eq!(st, StatusCode::OK);
    let (st, _) = ask(&app, &cred6, &w).await;
    assert_eq!(st, StatusCode::OK);

    clean(&pool, &w).await;
}

#[tokio::test]
async fn disabled_without_a_desktop_token() {
    let _g = LOCK.lock().await;
    let Some(state) = test_state(None).await else {
        return;
    };
    let app = routes::build_router(state);
    let (st, body) = req(
        &app,
        Method::POST,
        "/agent/v1/pair",
        None,
        Some(json!({"client_name":"x","scopes":["read:units"]})),
    )
    .await;
    assert_eq!(st, StatusCode::FORBIDDEN);
    assert_eq!(body["error"]["code"], "agent_access_disabled");
}

/// Regressions for review findings: grant-limited provenance, ranking past
/// out-of-scope hits, honest audit history, and expiry of approved pairings.
#[tokio::test]
async fn review_regressions() {
    let _g = LOCK.lock().await;
    let Some(state) = test_state(Some(DESKTOP)).await else {
        return;
    };
    let pool = state.pool.clone();
    let w = format!("zq{}", Uuid::new_v4().simple());
    clean(&pool, &w).await;
    let app = routes::build_router(state);

    let doc_a = artifact(&pool, "document_text", &format!("{w}a.md")).await;
    let doc_b = artifact(&pool, "document_text", &format!("{w}b.md")).await;
    let proj_a = project_with(&pool, &format!("{w}A"), doc_a).await;
    project_with(&pool, &format!("{w}B"), doc_b).await;

    // One unit sourced from BOTH projects. Its text appears once; the other
    // project's source quote is a distinct secret.
    let shared = unit(&pool, &format!("{w} shared fact"), doc_a, None).await;
    let doc_seg: Uuid = sqlx::query_scalar(
        "INSERT INTO documents (artifact_id, extraction_status) VALUES ($1, 'completed')
         ON CONFLICT (artifact_id) DO UPDATE SET artifact_id = EXCLUDED.artifact_id RETURNING id",
    )
    .bind(doc_b)
    .fetch_one(&pool)
    .await
    .unwrap();
    let seg: Uuid = sqlx::query_scalar(
        "INSERT INTO document_segments (document_id, seq, content, content_hash, units_extracted_at)
         VALUES ($1, 99, 'x', $2, now()) RETURNING id",
    )
    .bind(doc_seg)
    .bind(hex::encode(Sha256::digest(format!("{w}segb").as_bytes())))
    .fetch_one(&pool)
    .await
    .unwrap();
    sqlx::query(
        "INSERT INTO atomic_unit_provenance (atomic_unit_id, artifact_id, document_segment_id, quote)
         VALUES ($1, $2, $3, $4)",
    )
    .bind(shared)
    .bind(doc_b)
    .bind(seg)
    .bind(format!("{w} SECRET-QUOTE-FROM-PROJECT-B"))
    .execute(&pool)
    .await
    .unwrap();

    // 105 out-of-scope units that rank above the in-scope one.
    for i in 0..105 {
        unit(&pool, &format!("{w} {w} {w} noise {i}"), doc_b, None).await;
    }

    let (cred, cid) = issue(
        &app,
        json!(["read:units", "read:provenance"]),
        json!({"project_ids": [proj_a]}),
    )
    .await;
    let (st, body) = ask(&app, &cred, &w).await;
    assert_eq!(st, StatusCode::OK, "{body}");
    // The in-scope unit is found even though >100 stronger hits are out of scope.
    assert_eq!(ids(&body), vec![format!("{w} shared fact")], "{body}");
    let item = &body["items"][0];
    assert_eq!(item["source_count"], 1, "ungranted source counted: {body}");
    let text = body.to_string();
    assert!(!text.contains("SECRET-QUOTE-FROM-PROJECT-B"), "{text}");
    assert_eq!(item["provenance"].as_array().unwrap().len(), 1);

    // max_chars bounds everything returned for an item, provenance included.
    let (_, tiny) = req(
        &app,
        Method::POST,
        "/agent/v1/context",
        Some(&cred),
        Some(json!({"query": w, "max_chars": 500})),
    )
    .await;
    assert!(tiny.to_string().len() < 2000);

    // Unknown credentials show up in the owner's log.
    let (st, _) = ask(&app, "gat_unknown", &w).await;
    assert_eq!(st, StatusCode::UNAUTHORIZED);
    let (_, log) = req(
        &app,
        Method::GET,
        "/api/v1/agent-access/log",
        Some(DESKTOP),
        None,
    )
    .await;
    assert!(log["items"]
        .as_array()
        .unwrap()
        .iter()
        .any(|e| e["reason"] == "unknown_credential"));

    // Missing and malformed authorization values are logged without storing
    // the header or any token material.
    let (missing_status, _) = req(&app, Method::GET, "/agent/v1/whoami", None, None).await;
    assert_eq!(missing_status, StatusCode::UNAUTHORIZED);
    let (malformed_status, _) =
        req(&app, Method::GET, "/agent/v1/whoami", Some("not-an-agent-token"), None).await;
    assert_eq!(malformed_status, StatusCode::UNAUTHORIZED);

    // Invalid query inputs are also represented as denied audit events.
    let (invalid_status, _) = req(
        &app,
        Method::POST,
        "/agent/v1/context",
        Some(&cred),
        Some(json!({"query": "   "})),
    )
    .await;
    assert_eq!(invalid_status, StatusCode::BAD_REQUEST);

    let (_, expanded_log) = req(
        &app,
        Method::GET,
        "/api/v1/agent-access/log",
        Some(DESKTOP),
        None,
    )
    .await;
    let reasons: Vec<&str> = expanded_log["items"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(|entry| entry["reason"].as_str())
        .collect();
    assert!(reasons.contains(&"missing_or_malformed_authorization"));
    assert!(reasons.contains(&"invalid_query"));
    assert!(
        !expanded_log.to_string().contains("not-an-agent-token"),
        "raw authorization material must not enter the audit log"
    );

    // Oversized queries use the same denial path as empty queries.
    let (oversized_status, _) = req(
        &app,
        Method::POST,
        "/agent/v1/context",
        Some(&cred),
        Some(json!({"query": "x".repeat(501)})),
    )
    .await;
    assert_eq!(oversized_status, StatusCode::BAD_REQUEST);
    let (_, oversized_log) = req(
        &app,
        Method::GET,
        "/api/v1/agent-access/log",
        Some(DESKTOP),
        None,
    )
    .await;
    assert!(oversized_log["items"]
        .as_array()
        .unwrap()
        .iter()
        .any(|entry| entry["reason"] == "invalid_query"));

    // Re-approval resets quotas without rewriting the audit history.
    for _ in 0..21 {
        ask(&app, &cred, &w).await;
    }
    let (st, _) = ask(&app, &cred, &w).await;
    assert_eq!(st, StatusCode::FORBIDDEN);
    let ok_before: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM agent_access_log WHERE credential_id = $1::uuid AND outcome = 'ok'",
    )
    .bind(&cid)
    .fetch_one(&pool)
    .await
    .unwrap();
    req(
        &app,
        Method::POST,
        &format!("/api/v1/agent-access/credentials/{cid}/reapprove"),
        Some(DESKTOP),
        None,
    )
    .await;
    let ok_after: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM agent_access_log WHERE credential_id = $1::uuid AND outcome = 'ok'",
    )
    .bind(&cid)
    .fetch_one(&pool)
    .await
    .unwrap();
    assert_eq!(ok_before, ok_after, "audit outcomes were rewritten");
    let (st, _) = ask(&app, &cred, &w).await;
    assert_eq!(st, StatusCode::OK);

    // An approved pairing that expires before it is claimed issues nothing.
    let (_, p) = req(
        &app,
        Method::POST,
        "/agent/v1/pair",
        None,
        Some(json!({"client_name": "late", "scopes": ["read:units"]})),
    )
    .await;
    let rid = p["request_id"].as_str().unwrap();
    let secret = p["poll_secret"].as_str().unwrap();
    let (st, _) = req(
        &app,
        Method::POST,
        &format!("/api/v1/agent-access/pairings/{rid}/approve"),
        Some(DESKTOP),
        Some(json!({"project_ids": [proj_a]})),
    )
    .await;
    assert_eq!(st, StatusCode::OK);
    sqlx::query("UPDATE agent_pairing_requests SET expires_at = now() - interval '1 second' WHERE id = $1::uuid")
        .bind(rid)
        .execute(&pool)
        .await
        .unwrap();
    let (st, body) = req(
        &app,
        Method::POST,
        &format!("/agent/v1/pair/{rid}/claim"),
        None,
        Some(json!({"poll_secret": secret})),
    )
    .await;
    assert_eq!(st, StatusCode::FORBIDDEN, "{body}");
    assert!(body.get("credential").is_none());

    clean(&pool, &w).await;
}
