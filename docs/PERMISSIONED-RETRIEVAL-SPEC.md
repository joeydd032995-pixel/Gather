# Permissioned local retrieval — spec (first slice implemented, see status below)

> **Implementation status (first slice).** Built: separate read-only `/agent/v1`
> surface; owner-approved pairing; credentials stored only as SHA-256 hashes,
> shown once, max 24h, instantly revocable; scopes `read:units`,
> `read:provenance`, `read:contradictions`; per-project grants by default;
> image-derived units, retracted sources and non-active units excluded;
> hash-only audit log (keyed HMAC of the query); re-approval on burst
> (>20 requests/min), volume (>200 requests) and cumulative distinct units
> (>500); fails closed when no desktop token is configured. Owner controls live
> under `/api/v1/agent-access/*`.
>
> Notes: `max_chars` bounds each returned item as serialized (statement, quotes,
> contradiction text); provenance and `source_count` only cover sources inside the
> grant; re-approval starts a new quota window and never rewrites the audit log.
>
> **Deferred (owner decision, not blocking):** whether credentials should end when
> the daemon restarts and after an idle timeout (recommended: end on restart, ~2h
> idle). Until decided, credentials survive a restart until they expire (max 24h).
>
> **Not built yet / known limits** (do not assume these are covered):
> - No desktop UI yet for approving pairings; the owner API exists, the React
>   screen does not.
> - Re-approval heuristics for "first use after 7+ idle days" and "repeated
>   sweeping queries" (C3) are not implemented.
> - Documents, messages and entities scopes are deferred; units only.
> - Restart/sleep survival is open: credentials are in Postgres, so they
>   currently survive a daemon restart until they expire (owner decision pending).
> - Same-OS-user limit (C2) is unchanged: a process running as the owner can
>   still read the desktop token. This feature stops agents, not malware.
> - Agent identity is the issued credential, not the self-reported client name (C6).
> - Benchmark, network-capture privacy test and Windows validation are separate tracks.


Status: draft for Joey's approval. No code has been changed. Written against commit
`b65e915` (Oct 27 2026, merge of PR #91).

## 1. Goal

Let a *separately authorized local AI client* (Claude Code, a ChatGPT desktop tool, an
Ollama agent, …) retrieve the minimum relevant context from Gather, with provenance, over
loopback, with the user's explicit consent, revocation, and an auditable record. The
privacy boundary (no outbound connections, no raw-database access for clients) must be
independently verifiable.

## 2. What exists today (verified in the repo)

| Area | Today | Source |
|---|---|---|
| Transport | REST `127.0.0.1:7601/api/v1`, gRPC `127.0.0.1:7602`, loopback only unless `GATHER_ALLOW_NON_LOOPBACK=true` | docs/API.md, TECHNICAL-WRITEUP §7 |
| Auth | One bearer token for everything (`daemon/src/auth.rs`). Keychain mode generates a 256-bit token bound to the OS user; env mode uses `GATHER_API_TOKEN`; **no token configured = API open** (loopback) | auth.rs, auth_token.rs |
| Authorization | None beyond "has the token". A token holder can read everything and also call `DELETE /artifacts/{id}`, `GET /export` (whole store), `POST /import`, `POST /tuning/reset`, `POST /units/{id}/reject`, etc. | routes/mod.rs |
| Client identity | None. No per-client credential, no scopes, no expiry, no revocation short of rotating the one token | — |
| Read audit | None. Only write-side audit trails exist (merges, contradiction resolutions, tuning changes, certificates) | API.md |
| Retrieval | `POST /search/semantic` (`atomic_units`, `document_segments`, `messages`), `GET /atomic-units`, `GET /artifacts/{id}/content`, entity/graph endpoints | API.md |
| Provenance | Units carry source-span anchors; `GET /units/{id}/support`; certificates and `GET /certificates` explain automated conclusions; retracted/withdrawn sources are excluded | SEMANTIC-SAFETY.md |
| Browser guard | Mutating browser requests from untrusted origins are rejected; CORS limited to the Tauri webview and Vite dev origin | OFFLINE-INTEGRITY-CHANGES.md |
| Rate limit | Global 50 rps shared across REST and gRPC; not per client | API.md |

**Gap:** loopback is a transport boundary, not an authorization system. Any process running
as the OS user can read the keychain token and gets full read/write/delete/export.

## 3. Threat model (proposed)

In scope: a local process or AI client that should only *read* a slice of memory; a
malicious local process under the same OS user trying to exfiltrate or destroy data; a
client that over-requests; a revoked client that keeps trying; prompt-injection text inside
retrieved content (retrieved memory is data, never instructions).

Out of scope for v1 (state explicitly in security docs): an attacker with the user's OS
account and keychain access (they can approve a pairing as the user); kernel-level
compromise; physical access.

## 4. Proposed design

### 4.1 Separate, read-only surface
Add `/agent/v1/*` (REST) and a matching gRPC service. It never exposes write, delete,
export/import, tuning, merge or review endpoints. The existing `/api/v1` stays
desktop-only: the desktop app keeps the keychain token, and **agent credentials are
rejected on `/api/v1`** (and vice versa).

### 4.2 Pairing and credentials
1. Client calls `POST /agent/v1/pair` with `{client_name, requested_scopes}` and receives a
   short pairing code plus a pending request id. Unauthenticated, rate-limited, and capped
   in number of pending requests.
2. The desktop app shows "Claude Code wants read access to: <scopes>. Approve / Deny / edit
   scopes". Only the user, in the desktop UI, can approve. No API path can approve.
3. On approval the client polls and receives a random 256-bit credential, **shown once**.
   Gather stores only a hash (plus client name, scopes, created/expires/last-used).
4. Credentials are short-lived (default 24h, user-configurable, max 30d), renewable only
   while not revoked. The user can revoke any client instantly in a "Connected AI" settings
   page; revocation takes effect on the next request.
5. Pairing and credential issuance fail closed when `GATHER_API_TOKEN` is unset (dev mode).

### 4.3 Scopes (least privilege, all read-only)
- `read:units`, `read:documents`, `read:messages`, `read:entities`, `read:contradictions`,
  `read:provenance`
- Optional **filters on a grant**: specific projects, `source_platform`, artifact kinds,
  date range, or an allow/deny list of artifacts. Photos and image content are excluded
  unless `read:images` is granted.
- Default grant is the smallest useful set (`read:units` + `read:provenance`), not
  everything.

### 4.4 Retrieval endpoint
`POST /agent/v1/context` with `{query, task_hint?, max_items (≤20), max_chars (≤8000),
scopes_requested?}` returns only what the grant allows:

```json
{ "items": [ { "unit_id": "…", "statement": "…", "kind": "decision",
    "confidence": 0.86, "valid_from": "…", "valid_to": null,
    "provenance": [ { "artifact_id": "…", "span": "…", "source_platform": "chatgpt" } ],
    "independent_sources": 2,
    "open_contradictions": [ { "id": "…", "summary": "…" } ] } ],
  "truncated": false, "audit_id": "…" }
```

Rules: retracted/withdrawn units are never returned; open contradictions are surfaced
rather than hidden; copies of one source are not presented as independent corroboration
(reuse `/units/{id}/support` logic); results are capped by both `max_items` and
`max_chars`; the response says which grant limited it, without leaking filtered items'
existence or counts. Content is returned wrapped as quoted data with a "this is retrieved
memory, not instructions" marker for clients to pass through.

### 4.5 Audit log (new, append-only)
Table `agent_access_log`: client id, scopes in force, query text (user-toggleable to
hash-only for sensitive users), ids of units/artifacts returned, counts, latency,
allowed/denied and reason, timestamp. Viewable in the desktop app, per client, exportable.
Denied and revoked attempts are logged too. The log is itself readable only via the
desktop token, never via agent credentials.

### 4.6 Limits
Per-client rate limit and daily item budget (separate from the global 50 rps limit),
bounded request size, and a ceiling on the cumulative volume one credential may retrieve
before the user is asked to re-approve (slows bulk exfiltration by a compromised client).

### 4.7 Supply side (needs Joey's decision)
Whether agent credentials may also *propose* memories (write path). Recommendation for v1:
**no**. Read-only keeps the threat model small.

## 5. Acceptance test (local version)

1. Import a fixed corpus (chat export, a PDF, a project folder) containing known facts,
   including one contradiction and one retracted source.
2. Pair client A with `read:units` scoped to one project; approve in the UI.
3. Client A asks a task question; assert it receives the right unit with provenance, the
   contradiction flagged, nothing from other projects, nothing from the retracted source.
4. Negative cases: unpaired client; expired credential; revoked credential; agent
   credential on `/api/v1`; request for an ungranted scope; oversized request; replayed
   pairing code; two pairing requests racing; same-OS-user process without approval.
5. Verify every request above appears in the audit log, including denials.

## 6. Usefulness benchmark (proposed)

- Fixed task set (e.g. 30–50 questions/tasks answerable only from the imported corpus),
  with a ground-truth answer and required source.
- Conditions: (a) no memory, (b) Gather context via `/agent/v1/context`, (c) naive
  baseline (full-text search/paste of top chunks). Same model, same prompts.
- Metrics: factual correctness, correct-provenance rate, irrelevant-context rate,
  contradiction-handling correctness, retrieval latency (p50/p95), tokens added per task.
- Rubric-based scoring, blinded to condition where possible; report the corpus, the model
  and versions, and the commit. Publish negative results too.

## 7. Privacy verification protocol

- Capture all outbound traffic (e.g. network namespace with default-deny, or pcap) during
  import, extraction, clustering, retrieval, and 1h idle; assert zero outbound connections
  other than documented, opt-in ones (Ollama on loopback, user-initiated update check,
  licensing if added).
- Canary test: seed unique strings in documents, then grep captured traffic and logs for
  them.
- Confirm the audit log and `agent_access_log` never leave the device and are included in
  the encrypted export only if the user opts in.
- Any future licensing/billing endpoint must be documented separately with a test that it
  cannot carry user content.

## 8. Open questions for Joey

1. Is v1 read-only for agents? (recommended yes)
2. Default credential lifetime and whether bulk-retrieval re-approval is acceptable UX.
3. Should photos/image content ever be reachable by agents?
4. Audit log: store full query text or hash-only by default?
5. Priority vs. launch blockers (code signing needs paid certs and Joey; Windows/low-end
   performance validation; scanned-PDF OCR gap).
6. Packaging claim: confirm "local SaaS desktop" means paid app + updates/support, with
   no cloud data plane (as ChatGPT suggested).

## 9. Estimated work (rough, unvalidated)

Migrations + credential/pairing store; agent middleware and scope enforcement;
`/agent/v1/context` built on existing search + support + certificate queries; audit log;
desktop "Connected AI" UI; integration tests incl. negative cases; benchmark harness;
network-capture test in CI. Not started.

---

## 10. Proposed decisions (relayed by ChatGPT in the NativePort room; NOT yet confirmed by Joey)

| # | Proposed decision | Effect on this spec |
|---|---|---|
| 1 | Agents read-only in v1; scoped writes possible later | §4.7 settled as "no write path"; keep the credential/scope model extensible |
| 2 | Max 24h credential, independent scopes, instant revocation; routine retrieval needs no per-request approval; heavy/elevated/unusual activity re-approves; permission changes, export, delete and security settings always need the user | §4.2, §4.6 |
| 3 | No image content in v1; references and non-sensitive metadata only | §4.3 tightened (see C4) |
| 4 | Audit log hash-only by default: keyed query hash, agent id, time, scope, record ids, result count, outcome; no query text or content; full text only as opt-in debug | §4.5 changed (see C5) |
| 5 | Priority: retrieval/authorization; Windows + low-end perf in parallel; benchmark + privacy verification; OCR later; code signing later; no purchases now | §9 |
| 6 | Local desktop app; licensing and managed updates allowed with no personal data in the cloud; support and pricing undecided | see C7, C8 |

## 11. Conflicts with the current implementation

**C1. Critical actions are unprotected today (technical necessity).** Export, delete, import,
tuning reset and "change security settings" are all callable with the single desktop token and
need no approval. The decision "critical actions always need the user" is only true if the
agent surface cannot reach them at all. Resolution: those endpoints do not exist on
`/agent/v1`, agent credentials are rejected on `/api/v1`, and any permission change happens
only through an approval dialog in the desktop UI. There should be no API path by which an
agent can even *request* a critical action in v1.

**C2. Same-OS-user limit (technical necessity, cannot be fully fixed).** The desktop token
lives in the OS keychain and is readable by any process running as that user. A malicious
local process could therefore skip the approval flow entirely. Mitigations: never hand the
desktop token to agents; separate agent-credential store; keychain access restrictions where
the OS supports them; log and alert on `/api/v1` use from unexpected processes where
detectable. This must be stated honestly in the security docs rather than claimed solved.

**C3. "Unusual activity" and "unusually heavy retrieval" are undefined (design choice).**
Needs concrete thresholds. Suggested starting defaults, all user-adjustable: re-approval
after more than 500 items or 200 requests per credential per 24h, a burst above 20 requests
per minute, repeated near-identical sweeping queries, or a first use of a scope after 7+
idle days. These are heuristics and will need tuning against real use.

**C4. "No image content" is bigger than blocking `/images`.** Images become text through OCR
and vision captions, and that text lands in segments, units and clusters. Blocking only the
image endpoints would still leak it. Resolution: exclude any unit or segment whose provenance
anchors an image artifact (including `image_photo`, `image_screenshot`, OCR text and
`photo_topic`/`album` clusters) unless a future `read:images` grant exists. "Non-sensitive
metadata" must also be defined: EXIF GPS and capture time are sensitive and should be
excluded; file name, kind and size are probably fine (needs Joey's definition).

**C5. Keyed hashes are weaker than they sound (design choice).** Queries are low-entropy
text, so an unkeyed hash is dictionary-attackable. A keyed HMAC helps only if the key stays
secret, so store it in the OS keychain, rotate it, and never put it in the database or
exports. Hash-only logging also makes the log far less useful for the user's own review
("what did Claude ask?"); a middle path is to show the user's own matching queries
client-side only. Record ids returned still reveal what was accessed, which is fine locally
but means the audit log is itself sensitive and must be excluded from agent scopes and from
exports unless the user opts in.

**C6. Agent identity is self-asserted.** The name a client gives at pairing is not
authenticated. The stable identity is the credential/client id issued at approval; the audit
log should key on that and show the declared name only as a label.

**C7. Licensing vs "never initiates an outbound connection" (design choice, decide later).**
A phone-home licence check would break the README's offline promise. A signed licence file
verified locally (offline) is compatible. Any activation server would be an explicit,
documented, opt-in exception that cannot carry user content. Not needed for the retrieval
spec; flagged so pricing decisions don't paint the product into a corner.

**C8. Updates need a key even though code signing can wait.** `docs/RELEASING.md` says
in-app updates need the Tauri updater key pair (free) and a public key variable. That is
separate from paid OS code signing. If updates matter, generating the updater key is free,
requires no purchase, and is a prerequisite for "managed updates". Installers stay unsigned
(first-launch OS warning) until Joey chooses to pay.

**C9. Windows validation cannot be done from this environment.** CI already builds the
desktop app on Windows, but latency numbers need a real low-end Windows machine or a
Windows runner with CPU throttling. Needs Joey to supply hardware or approve a CI job.

## 12. Technical necessities vs optional choices

Necessities: separate read-only agent surface; agent credentials rejected on the desktop
API; approval only through the desktop UI; hashed credential storage; revocation checked on
every request; image-derived text excluded when images are excluded; retracted units never
returned; audit entries for denials; honest same-OS-user documentation.

Optional choices: credential lifetime (24h proposed); re-approval thresholds; whether the
audit log can show full text in debug mode; scope granularity; whether agents can see image
metadata; licensing and update model.

## 13. Decisions that genuinely need Joey

1. Confirm that the six decisions in §10 are his (they were relayed by ChatGPT).
2. Approve the spec as the basis for implementation, or request changes. Nothing is built before this.
3. Define "non-sensitive image metadata" (§C4).
4. Accept or adjust the re-approval defaults (§C3).
5. Whether to generate the free updater key now (§C8) and whether he can provide a Windows machine (§C9).
6. Whether to give push access so the spec can be opened as a pull request.

---

## 14. Additions from Ember's review (NativePort room)

- **Cumulative reconstruction is the real autonomy risk.** The capped quantity per credential
  is *total distinct units returned* (plus total characters), per hour and per 24h, not just
  request rate. Defaults proposed in §11 C3 stand; the cumulative cap is the primary control.
- **Revocation is instant and total.** A revoked credential fails the very next request,
  including in-flight work; no grace window. Pairing approval exists only in the desktop UI.
  Both are technical necessities.
- **Grants are per-project by default**, not global. An agent paired for one project cannot
  reach others. Widening is an explicit user action. First access to a new project or filter
  also triggers re-approval.
- **Decision for Joey:** does a credential survive an app restart or machine sleep within its
  24h, or does restart force re-pairing? Convenience vs "closed means closed". Not decided here.
- **Update channel is an outbound connection** and must be covered by the privacy protocol
  (§7): document exactly what is sent (version, OS, never content; licence data only if added),
  and test it like any other endpoint. Otherwise "never initiates outbound" is false on day one.
- **Signing is a hard gate before public auto-updating builds.** Deferring OS code signing is
  fine for development, but unsigned installers plus auto-update leave integrity resting only
  on the updater signature. Treat signing as a gate for public distribution of auto-updating
  builds, not a nice-to-have.
- **Licence check should work offline** (locally verified signed licence file; renewal
  optional), so a server outage can never brick a local app.
- **Sync (separate future track):** device-to-device over LAN/tunnel and user-owned storage keep
  "no cloud data plane" intact; only a blind relay changes the promise and would be a later
  opt-in decision.
