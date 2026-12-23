//! Frozen synthetic retrieval benchmark. Run with DATABASE_URL set:
//! cargo test --test agent_retrieval_benchmark -- --nocapture
//! Measures retrieval ranking and authorization only; not LLM answer quality,
//! outbound-network privacy, or target-device performance.
use axum::{
    body::Body,
    http::{header, Method, Request, StatusCode},
};
use gather_daemon::config::Config;
use gather_daemon::{db, routes, AppState};
use http_body_util::BodyExt;
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use std::{collections::HashSet, sync::Arc};
use tower::ServiceExt;
use uuid::Uuid;

const DESKTOP: &str = "gather-agent-benchmark-desktop-token";
const TASKS_PER_PROJECT: usize = 20;
const K: usize = 5;

async fn state() -> Option<AppState> {
    let Ok(url) = std::env::var("DATABASE_URL") else {
        eprintln!("skipping retrieval benchmark: DATABASE_URL not set");
        return None;
    };
    let pool = db::connect(&url).await.expect("db connect");
    db::migrate(&pool).await.expect("migrations");
    let mut config = Config::for_tests(url);
    config.api_token = Some(DESKTOP.to_string());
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
    token: Option<&str>,
    body: Option<Value>,
) -> (StatusCode, Value) {
    let mut b = Request::builder().method(method).uri(uri);
    if let Some(t) = token {
        b = b.header(header::AUTHORIZATION, format!("Bearer {t}"));
    }
    let body = match body {
        Some(v) => {
            b = b.header(header::CONTENT_TYPE, "application/json");
            Body::from(v.to_string())
        }
        None => Body::empty(),
    };
    let res = app.clone().oneshot(b.body(body).unwrap()).await.unwrap();
    let status = res.status();
    let bytes = res.into_body().collect().await.unwrap().to_bytes();
    (
        status,
        serde_json::from_slice(&bytes).unwrap_or(Value::Null),
    )
}

async fn artifact(pool: &sqlx::PgPool, name: &str) -> Uuid {
    sqlx::query_scalar("INSERT INTO artifacts (kind, byte_size, content_hash, raw_content, original_filename) VALUES ('document_text',1,$1,'\\x00',$2) RETURNING id")
        .bind(hex::encode(Sha256::digest(name.as_bytes()))).bind(name).fetch_one(pool).await.unwrap()
}

async fn unit(
    pool: &sqlx::PgPool,
    statement: &str,
    artifact_id: Uuid,
    image_id: Option<Uuid>,
) -> Uuid {
    let id: Uuid = sqlx::query_scalar("INSERT INTO atomic_units (kind,statement,statement_hash,extraction_method,contradiction_scanned_at) VALUES ('fact',$1,$2,'manual',now()) RETURNING id")
        .bind(statement).bind(hex::encode(Sha256::digest(statement.as_bytes()))).fetch_one(pool).await.unwrap();
    let segment: Option<Uuid> = if image_id.is_some() {
        None
    } else {
        let doc: Uuid = sqlx::query_scalar("INSERT INTO documents (artifact_id,extraction_status) VALUES ($1,'completed') RETURNING id")
            .bind(artifact_id).fetch_one(pool).await.unwrap();
        Some(sqlx::query_scalar("INSERT INTO document_segments (document_id,seq,content,content_hash,units_extracted_at) VALUES ($1,1,$2,$3,now()) RETURNING id")
            .bind(doc).bind(statement).bind(hex::encode(Sha256::digest(format!("segment:{statement}").as_bytes())))
            .fetch_one(pool).await.unwrap())
    };
    sqlx::query("INSERT INTO atomic_unit_provenance (atomic_unit_id,artifact_id,document_segment_id,image_id,quote) VALUES ($1,$2,$3,$4,$5)")
        .bind(id).bind(artifact_id).bind(segment).bind(image_id).bind(statement).execute(pool).await.unwrap();
    id
}

async fn project(pool: &sqlx::PgPool, name: &str) -> Uuid {
    sqlx::query_scalar("INSERT INTO projects (name,source) VALUES ($1,'folder') RETURNING id")
        .bind(name)
        .fetch_one(pool)
        .await
        .unwrap()
}
async fn attach(pool: &sqlx::PgPool, project: Uuid, artifact: Uuid) {
    let path = format!("fixture-{artifact}.md");
    sqlx::query("INSERT INTO project_items (project_id,item_kind,name,path,depth,artifact_id,status) VALUES ($1,'file',$2,$2,0,$3,'ingested')")
        .bind(project).bind(path).bind(artifact).execute(pool).await.unwrap();
}
async fn credential(app: &axum::Router, project: Uuid, name: &str) -> String {
    let (s, p) = req(
        app,
        Method::POST,
        "/agent/v1/pair",
        None,
        Some(json!({"client_name":name,"scopes":["read:units","read:provenance"]})),
    )
    .await;
    assert_eq!(s, StatusCode::OK, "{p}");
    let rid = p["request_id"].as_str().unwrap();
    let secret = p["poll_secret"].as_str().unwrap();
    let (s, a) = req(
        app,
        Method::POST,
        &format!("/api/v1/agent-access/pairings/{rid}/approve"),
        Some(DESKTOP),
        Some(json!({"project_ids":[project],"lifetime_hours":24})),
    )
    .await;
    assert_eq!(s, StatusCode::OK, "{a}");
    let (s, c) = req(
        app,
        Method::POST,
        &format!("/agent/v1/pair/{rid}/claim"),
        None,
        Some(json!({"poll_secret":secret})),
    )
    .await;
    assert_eq!(s, StatusCode::OK, "{c}");
    c["credential"].as_str().unwrap().to_string()
}
fn percentile(v: &[f64], p: f64) -> f64 {
    if v.is_empty() {
        0.0
    } else {
        v[((v.len() - 1) as f64 * p).ceil() as usize]
    }
}

#[tokio::test]
async fn frozen_40_query_retrieval_benchmark() {
    let Some(state) = state().await else { return };
    let pool = state.pool.clone();
    let prefix = format!("gatherbench{}", Uuid::new_v4().simple());
    let pa = project(&pool, &format!("{prefix}-project-a")).await;
    let pb = project(&pool, &format!("{prefix}-project-b")).await;
    let app = routes::build_router(state);
    let ca = credential(&app, pa, &format!("{prefix}-agent-a")).await;
    let cb = credential(&app, pb, &format!("{prefix}-agent-b")).await;
    let mut fixtures = Vec::new();
    let mut project_a_ids = HashSet::new();
    let mut project_b_ids = HashSet::new();

    // Frozen 40-task corpus: 20 unique lexical anchors per project.
    for (pid, label, token) in [(pa, "alpha", ca.as_str()), (pb, "bravo", cb.as_str())] {
        for i in 0..TASKS_PER_PROJECT {
            let task = format!("{label}-{:02}", i + 1);
            let anchor = format!("gatherbench{label}{i:02}anchor");
            let statement = format!(
                "Synthetic benchmark fact {anchor}: {label} record {} has a stable test value.",
                i + 1
            );
            let a = artifact(&pool, &format!("{prefix}-{task}.md")).await;
            attach(&pool, pid, a).await;
            let id = unit(&pool, &statement, a, None).await;
            if label == "alpha" {
                project_a_ids.insert(id.to_string());
            } else {
                project_b_ids.insert(id.to_string());
            }
            fixtures.push((task, anchor, id, token.to_string(), label.to_string()));
        }
    }

    // Matching excluded controls: image-derived and retracted sources.
    let photo = artifact(&pool, &format!("{prefix}-excluded-photo.jpg")).await;
    attach(&pool, pa, photo).await;
    let image:Uuid=sqlx::query_scalar("INSERT INTO images (artifact_id,ocr_text,ocr_status) VALUES ($1,'synthetic OCR','completed') RETURNING id")
        .bind(photo).fetch_one(&pool).await.unwrap();
    let image_unit = unit(
        &pool,
        "Synthetic image-derived distractor gatherbenchalpha00anchor",
        photo,
        Some(image),
    )
    .await;
    project_a_ids.insert(image_unit.to_string());
    let old = artifact(&pool, &format!("{prefix}-excluded-retracted.md")).await;
    attach(&pool, pa, old).await;
    let retracted_unit = unit(
        &pool,
        "Synthetic retracted distractor gatherbenchalpha01anchor",
        old,
        None,
    )
    .await;
    project_a_ids.insert(retracted_unit.to_string());
    sqlx::query("UPDATE artifacts SET retracted_at=now() WHERE id=$1")
        .bind(old)
        .execute(&pool)
        .await
        .unwrap();

    let mut rows = Vec::new();
    let mut latencies = Vec::new();
    let (mut recall, mut precision, mut rr, mut ndcg) = (0.0, 0.0, 0.0, 0.0);
    let (mut scope_leaks, mut exclusion_leaks) = (0usize, 0usize);
    for (task, anchor, expected, token, label) in &fixtures {
        let start = std::time::Instant::now();
        let (status, body) = req(
            &app,
            Method::POST,
            "/agent/v1/context",
            Some(token),
            Some(json!({"query":anchor,"max_items":K,"max_chars":8000})),
        )
        .await;
        let ms = start.elapsed().as_secs_f64() * 1000.0;
        assert_eq!(status, StatusCode::OK, "{task}: {body}");
        let items = body["items"].as_array().expect("items");
        let ids: Vec<String> = items
            .iter()
            .filter_map(|x| x["id"].as_str().map(str::to_string))
            .collect();
        let expected = expected.to_string();
        let rank = ids.iter().position(|x| x == &expected);
        let hit = usize::from(rank.is_some()) as f64;
        recall += hit;
        precision += hit / ids.len().max(1) as f64;
        let reciprocal = rank.map(|r| 1.0 / (r + 1) as f64).unwrap_or(0.0);
        rr += reciprocal;
        let discounted_gain = rank.map(|r| 1.0 / ((r + 2) as f64).log2()).unwrap_or(0.0);
        ndcg += discounted_gain;
        for item in items {
            let statement = item["statement"].as_str().unwrap_or_default();
            if statement.contains("image-derived distractor")
                || statement.contains("retracted distractor")
            {
                exclusion_leaks += 1;
            }
            let allowed = if label == "alpha" {
                &project_a_ids
            } else {
                &project_b_ids
            };
            if item["id"].as_str().is_none_or(|id| !allowed.contains(id)) {
                scope_leaks += 1;
            }
        }
        latencies.push(ms);
        rows.push(json!({"task_id":task,"expected_unit_id":expected,"returned_unit_ids":ids,"rank":rank.map(|r|r+1),"latency_ms":ms,"truncated":body["truncated"]}));
    }
    latencies.sort_by(f64::total_cmp);
    let n = fixtures.len() as f64;
    let report = json!({
        "benchmark":"gather-agent-retrieval-v1",
        "fixture":{"tasks":fixtures.len(),"projects":2,"answerable_units":fixtures.len(),"excluded_distractors":2,"top_k":K,"personal_data":false},
        "metrics":{"recall_at_5":recall/n,"precision_at_5":precision/n,"mrr":rr/n,"ndcg_at_5":ndcg/n,
            "scope_leakage_count":scope_leaks,"exclusion_leakage_count":exclusion_leaks,
            "latency_p50_ms":percentile(&latencies,0.50),"latency_p95_ms":percentile(&latencies,0.95)},
        "per_query":rows
    });
    println!("AGENT_RETRIEVAL_BENCHMARK={report}");
    assert_eq!(scope_leaks, 0, "scope leakage must be zero");
    assert_eq!(exclusion_leaks, 0, "excluded content leakage must be zero");

    // Scoped cleanup: only records created by this run.
    sqlx::query("DELETE FROM agent_access_log WHERE client_name LIKE $1")
        .bind(format!("{prefix}%"))
        .execute(&pool)
        .await
        .unwrap();
    sqlx::query("DELETE FROM agent_returned_units WHERE credential_id IN (SELECT id FROM agent_credentials WHERE client_name LIKE $1)").bind(format!("{prefix}%")).execute(&pool).await.unwrap();
    sqlx::query("DELETE FROM agent_credentials WHERE client_name LIKE $1")
        .bind(format!("{prefix}%"))
        .execute(&pool)
        .await
        .unwrap();
    sqlx::query("DELETE FROM agent_pairing_requests WHERE client_name LIKE $1")
        .bind(format!("{prefix}%"))
        .execute(&pool)
        .await
        .unwrap();
    sqlx::query("DELETE FROM atomic_units WHERE statement LIKE $1")
        .bind(format!("%{prefix}%"))
        .execute(&pool)
        .await
        .unwrap();
    sqlx::query("DELETE FROM projects WHERE name LIKE $1")
        .bind(format!("{prefix}%"))
        .execute(&pool)
        .await
        .unwrap();
    sqlx::query("DELETE FROM artifacts WHERE original_filename LIKE $1")
        .bind(format!("{prefix}%"))
        .execute(&pool)
        .await
        .unwrap();
}
