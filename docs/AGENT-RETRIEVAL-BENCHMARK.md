# Agent retrieval benchmark and privacy verification

Status: protocol and evaluator specification; measurements are not yet run.
Target: PR #107 permissioned retrieval, branch `chatgpt/agent-retrieval-benchmark`.
This document does not authorize a merge or a production data export.

## 1. Questions this benchmark must answer

1. Does `/agent/v1/context` retrieve the correct memories for realistic tasks?
2. Does it return only memories and provenance inside the credential's grant?
3. Does it preserve useful provenance and expose contradictions without treating retrieved text as instructions?
4. What is the latency and response-size cost on the user's actual laptop?
5. Does personal content remain on-device during retrieval, including when embeddings are configured?

Do not collapse these into one score. Retrieval usefulness, authorization correctness, privacy, and device cost are separate acceptance gates.

## 2. Fixed evaluation corpus

Create a synthetic, non-personal corpus with at least:
- 2 projects, each with 20-30 active atomic units;
- 5 units with two provenance sources, including one cross-project unit;
- 3 explicit contradiction pairs;
- 3 retracted or withdrawn sources;
- 5 image-derived units that must remain excluded in v1;
- 10 plausible but irrelevant units sharing query terms.

Use generated identifiers and distinctive canary strings. Do not use the user's actual conversations, files, credentials, or private data.

Prepare 40 task queries before running the endpoint. Each row must contain:
- stable query ID and query text;
- expected relevant unit IDs (one or more);
- expected allowed project IDs;
- expected provenance artifact IDs;
- expected contradiction IDs, if any;
- whether the query is intentionally unanswerable.

Freeze the corpus and labels before evaluating. Do not tune queries or expected IDs after seeing results. Keep the corpus, labels, and raw responses in a local-only directory.

## 3. Comparison conditions

Run the same 40 tasks under these conditions:

A. No-memory baseline: answer using only the task prompt and no retrieved context.
B. Gather agent retrieval: call `POST /agent/v1/context` using the least-privilege credential.
C. Naive retrieval baseline: use the existing full-text/semantic search surface with a fixed top-k, then apply the same model prompt and output format.

Use the same model, model version, system prompt, temperature, and answer rubric for A/B/C. Record the exact configuration. If the same model cannot be held constant, do not compare answer-quality scores across conditions.

## 4. Metrics and definitions

Report the full distribution and per-query rows; do not publish only an aggregate score.

| Metric | Definition |
|---|---|
| Recall@k | relevant returned unit IDs / all expected relevant unit IDs |
| Precision@k | relevant returned unit IDs / all returned unit IDs |
| MRR | reciprocal rank of the first relevant unit, zero when none is returned |
| nDCG@k | graded ranking quality; binary relevance is acceptable for v1 |
| Provenance precision | returned provenance rows that are expected and grant-authorized / all returned provenance rows |
| Provenance coverage | expected authorized provenance rows returned / all expected authorized provenance rows |
| Scope leakage | count of returned unit, artifact, quote, or contradiction identifiers outside the grant; acceptance is exactly zero |
| Exclusion leakage | count of image-derived, retracted, withdrawn, or non-active content returned; acceptance is exactly zero |
| Contradiction correctness | expected contradiction surfaced and both sides authorized; report precision and recall |
| Latency | client-observed request duration; report p50 and p95 after 3 warmups |
| Response size | serialized response bytes and returned text characters |
| Truncation | fraction of tasks with `truncated=true`, plus whether a relevant result was lost |

Compute metrics separately for each project grant and for unanswerable queries. A zero-result response is correct for an unanswerable query; do not penalize it as a recall failure.

## 5. Execution record

For every run, record:
- Gather commit SHA and branch;
- OS, CPU, RAM, power mode, and available free memory;
- Postgres version and whether the database is local;
- model/provider and embedding configuration;
- corpus version/hash, query-set version/hash, grant scopes and project IDs;
- warmup count, measured run count, concurrency (start with 1);
- p50/p95 latency, response bytes, metric outputs, and any errors.

Start at concurrency 1. Run a second pass at concurrency 4 only if the single-client pass is stable. Do not use a shared or throttled CI runner to claim laptop performance. The actual low-end laptop measurement is a separate owner-run acceptance step.

## 6. Privacy / network-capture verification

### Safety boundary

Use only the synthetic corpus and a fresh local test database. Never capture or upload personal traffic. Do not route requests through a third-party proxy. Capture files stay local and should be deleted after the review unless the owner explicitly asks to retain them.

### Test procedure

1. Stop unrelated applications that may generate network traffic. Record the active network interfaces and existing local services.
2. Start packet capture on the test machine before launching Gather. Capture loopback and physical interfaces separately where the OS supports it.
3. Add a unique canary string to one synthetic memory, for example `GATHER_PRIVACY_CANARY_<random>`. Do not use a real secret.
4. Run a known successful context query and a denied request. Repeat with the configured embedding path, if enabled.
5. Stop capture and inspect DNS, destination IP/port, SNI/host metadata where visible, and HTTP payloads where unencrypted. Identify every non-loopback destination contacted during the test.
6. Search decoded payloads and application logs for the canary. Confirm it does not appear in any non-loopback request or telemetry payload.
7. Attribute every non-loopback connection to a process and purpose. Any unexplained destination, canary disclosure, or personal-content payload is a failure pending investigation.

### Interpretation limits

A packet capture showing no canary in visible payloads is not proof that no data was transmitted: encrypted payloads conceal content. Combine capture with process-level connection attribution and configuration review. A local Ollama request to loopback is not an external disclosure, but it must be recorded as a local dependency. Do not claim “zero outbound traffic” unless the capture and process attribution support that exact statement.

## 7. Acceptance gates

- Authorization: zero scope or project leakage, including provenance, quotes, contradiction metadata, and counts.
- Exclusions: zero image-derived, retracted, withdrawn, or non-active content.
- Audit: allowed and denied attempts represented without storing raw query text or content; malformed/missing auth and invalid query cases explicitly tested.
- Utility: report Recall@5, MRR, nDCG@5, provenance coverage, and answer correctness against the no-memory and naive baselines. No arbitrary pass threshold should be invented after results are known; agree thresholds before the measured run.
- Performance: report p50/p95 on the target laptop, not a CI proxy.
- Privacy: no canary in non-loopback payloads, and every external connection explained. Any unexplained connection blocks the privacy claim.

## 8. Results template

| Run | Commit | Grant | Model / embeddings | Recall@5 | MRR | nDCG@5 | Provenance coverage | Leakage | p50 ms | p95 ms | External destinations |
|---|---|---|---|---:|---:|---:|---:|---:|---:|---:|---|
| Not run | — | — | — | — | — | — | — | — | — | — | — |

Attach per-query metrics and the environment record to the run artifact. Keep raw captures and raw response bodies local; share only redacted summaries unless the owner explicitly authorizes otherwise.


## 9. Runnable retrieval harness

The repository now includes a database-backed integration benchmark:

```sh
DATABASE_URL=<local-test-postgres-url> cargo test --test agent_retrieval_benchmark -- --nocapture
```

It seeds a synthetic 40-task corpus across two projects, pairs one read-only credential per project, and queries the live `/agent/v1/context` router. The fixture includes matching image-derived and retracted distractors. It prints one `AGENT_RETRIEVAL_BENCHMARK=<json>` line containing per-query IDs/ranks/latencies and aggregate Recall@5, Precision@5, MRR, nDCG@5, scope/exclusion leakage counts, and p50/p95 latency. The test asserts both leakage counts are zero and cleans up rows created by its run.

This harness intentionally measures retrieval and authorization only. It does not provide the no-memory or naive-search answer-quality comparison, model scoring, packet capture, or real target-device performance measurement. Those remain separate benchmark tracks. Do not interpret shared CI latency as a low-end laptop result.
