import { useEffect, useState } from "react";
import { Ban, Check, PlugZap, RefreshCw, ShieldCheck, X } from "lucide-react";
import {
  approveAgentPairing,
  denyAgentPairing,
  listAgentCredentials,
  listAgentLog,
  listAgentPairings,
  listProjects,
  reapproveAgentCredential,
  revokeAgentCredential,
  type AgentCredential,
  type AgentPairing,
  type AgentScope,
  type ProjectSummary,
} from "./api";
import { useAsync } from "./hooks/useAsync";
import {
  Badge,
  Button,
  Callout,
  EmptyState,
  Segmented,
  Skeleton,
  Switch,
  Toolbar,
  When,
  errorText,
} from "./ui";

const SCOPE_LABELS: Record<AgentScope, { title: string; desc: string }> = {
  "read:units": {
    title: "Statements",
    desc: "The facts Gather has learned, ranked for a question.",
  },
  "read:provenance": {
    title: "Where they came from",
    desc: "Short quotes and the file each statement was read from.",
  },
  "read:contradictions": {
    title: "Disagreements",
    desc: "Statements that conflict, when both sides are within the grant.",
  },
};

const LIFETIMES = [
  { value: "1", label: "1 hour" },
  { value: "4", label: "4 hours" },
  { value: "12", label: "12 hours" },
  { value: "24", label: "24 hours" },
];

const REFRESH_MS = 5000;

/** What each audit-log outcome means to the owner. Only "denied" is a refusal. */
const OUTCOME: Record<string, { tone: "success" | "danger" | "info"; label: string }> = {
  ok: { tone: "success", label: "Answered" },
  denied: { tone: "danger", label: "Refused" },
  pairing_requested: { tone: "info", label: "Asked to connect" },
  credential_issued: { tone: "info", label: "Access granted" },
};

function scopeNames(scopes: AgentScope[]): string {
  return scopes.map((s) => SCOPE_LABELS[s]?.title ?? s).join(", ") || "none";
}

function toggle<T>(list: T[], item: T): T[] {
  return list.includes(item) ? list.filter((x) => x !== item) : [...list, item];
}

/** One waiting request: pick what the AI may read, for how long, then approve. */
function PairingCard({
  pairing,
  projects,
  projectsReady,
  projectsError,
  onRetryProjects,
  availableScopes,
  onDone,
}: {
  pairing: AgentPairing;
  projects: ProjectSummary[];
  /** False while the project list is loading or failed to load. */
  projectsReady: boolean;
  projectsError: string | null;
  onRetryProjects: () => void;
  availableScopes: AgentScope[];
  onDone: () => void;
}) {
  const [lifetime, setLifetime] = useState("4");
  const [scopes, setScopes] = useState<AgentScope[]>(pairing.requested_scopes);
  const [projectIds, setProjectIds] = useState<string[]>([]);
  const [allProjects, setAllProjects] = useState(false);
  const [busy, setBusy] = useState<"approve" | "deny" | null>(null);
  const [error, setError] = useState<string | null>(null);

  // The server refuses every request without read:units, so an approval
  // without it would look connected but never work.
  const hasStatements = scopes.includes("read:units");
  const canApprove = projectsReady && hasStatements && (allProjects || projectIds.length > 0);

  const run = async (kind: "approve" | "deny") => {
    setBusy(kind);
    setError(null);
    try {
      if (kind === "approve") {
        await approveAgentPairing(pairing.id, {
          lifetime_hours: Number(lifetime),
          scopes,
          project_ids: allProjects ? [] : projectIds,
          all_projects: allProjects,
        });
      } else {
        await denyAgentPairing(pairing.id);
      }
      onDone();
    } catch (e) {
      setError(errorText(e));
    } finally {
      setBusy(null);
    }
  };

  return (
    <li className="panel agent-card">
      <div className="agent-head">
        <h3 className="agent-name">{pairing.client_name}</h3>
        <Badge tone="warning">Waiting for you</Badge>
        <span className="muted">
          Pairing code <strong className="agent-code">{pairing.pairing_code}</strong> — approve only
          if the AI shows the same code.
        </span>
      </div>
      <div className="agent-form">
        <fieldset className="agent-fieldset">
          <legend>What it may read</legend>
          {availableScopes.map((scope) => (
            <label key={scope} className="agent-check">
              <input
                type="checkbox"
                checked={scopes.includes(scope)}
                onChange={() => setScopes((s) => toggle(s, scope))}
              />
              <span>
                <strong>{SCOPE_LABELS[scope]?.title ?? scope}</strong>{" "}
                <span className="muted">{SCOPE_LABELS[scope]?.desc}</span>
              </span>
            </label>
          ))}
          {!hasStatements && (
            <p className="hint">
              Statements are required — without them the AI has nothing it can ask for.
            </p>
          )}
        </fieldset>
        <fieldset className="agent-fieldset">
          <legend>Which projects</legend>
          {projectsError && (
            <Callout
              title="Couldn't load your projects"
              action={
                <Button size="sm" onClick={onRetryProjects}>
                  Try again
                </Button>
              }
            >
              {projectsError}
            </Callout>
          )}
          {!projectsReady && !projectsError && <p className="hint">Loading your projects…</p>}
          {projectsReady &&
            !allProjects &&
            (projects.length === 0 ? (
              <p className="hint">No projects yet — add one first, or allow everything below.</p>
            ) : (
              projects.map((p) => (
                <label key={p.id} className="agent-check">
                  <input
                    type="checkbox"
                    checked={projectIds.includes(p.id)}
                    onChange={() => setProjectIds((ids) => toggle(ids, p.id))}
                  />
                  <span>{p.name}</span>
                </label>
              ))
            ))}
          <Switch
            checked={allProjects}
            onChange={setAllProjects}
            label="Everything in Gather"
            description="Grants every project, including ones you add later. Images and retracted files are never shared either way."
          />
        </fieldset>
        <fieldset className="agent-fieldset">
          <legend>How long</legend>
          <Segmented
            label="Access lifetime"
            options={LIFETIMES}
            value={lifetime}
            onChange={setLifetime}
          />
          <p className="hint">You can revoke it at any time; it stops working immediately.</p>
        </fieldset>
        {error && <Callout>{error}</Callout>}
        <div className="agent-actions">
          <Button
            variant="primary"
            icon={Check}
            onClick={() => run("approve")}
            loading={busy === "approve"}
            disabled={!canApprove || busy !== null}
          >
            Approve read-only access
          </Button>
          <Button
            icon={X}
            onClick={() => run("deny")}
            loading={busy === "deny"}
            disabled={busy !== null}
          >
            Deny
          </Button>
        </div>
      </div>
    </li>
  );
}

type CredentialState = "active" | "paused" | "revoked" | "expired";

function credentialState(c: AgentCredential, now = Date.now()): CredentialState {
  if (c.revoked_at) return "revoked";
  if (new Date(c.expires_at).getTime() <= now) return "expired";
  if (c.needs_reapproval) return "paused";
  return "active";
}

const STATE_BADGE: Record<
  CredentialState,
  { tone: "success" | "warning" | "danger" | "neutral"; label: string }
> = {
  active: { tone: "success", label: "Active" },
  paused: { tone: "warning", label: "Paused — needs your OK" },
  revoked: { tone: "danger", label: "Revoked" },
  expired: { tone: "neutral", label: "Expired" },
};

function CredentialCard({
  credential,
  projectNames,
  onChanged,
}: {
  credential: AgentCredential;
  projectNames: Map<string, string>;
  onChanged: () => void;
}) {
  const [busy, setBusy] = useState<"revoke" | "reapprove" | null>(null);
  const [error, setError] = useState<string | null>(null);
  const state = credentialState(credential);
  const badge = STATE_BADGE[state];
  const live = state === "active" || state === "paused";

  const run = async (kind: "revoke" | "reapprove") => {
    setBusy(kind);
    setError(null);
    try {
      if (kind === "revoke") await revokeAgentCredential(credential.id);
      else await reapproveAgentCredential(credential.id);
      onChanged();
    } catch (e) {
      setError(errorText(e));
    } finally {
      setBusy(null);
    }
  };

  const grant = credential.all_projects
    ? "Everything in Gather"
    : credential.project_ids.map((id) => projectNames.get(id) ?? "a removed project").join(", ") ||
      "No projects";

  return (
    <li className="panel agent-card">
      <div className="agent-head">
        <h3 className="agent-name">{credential.client_name}</h3>
        <Badge tone={badge.tone}>{badge.label}</Badge>
      </div>
      <div className="agent-meta">
        <span>Reads: {scopeNames(credential.scopes)}</span>
        <span>Projects: {grant}</span>
        <span>
          {live ? "Expires" : "Ended"}{" "}
          <When
            iso={live ? credential.expires_at : (credential.revoked_at ?? credential.expires_at)}
          />
        </span>
        <span>
          Last used {credential.last_used_at ? <When iso={credential.last_used_at} /> : "never"}
        </span>
        <span
          className="num"
          title="Counted since this access was approved or last re-approved; earlier answers are in the request log."
        >
          {credential.distinct_units_returned} statements shared since approval
        </span>
      </div>
      {state === "paused" && (
        <Callout tone="warning" title="Paused until you confirm">
          {credential.reapproval_reason ??
            "This AI went past its usage limits, so Gather stopped answering it."}
        </Callout>
      )}
      {error && <Callout>{error}</Callout>}
      {live && (
        <div className="agent-actions">
          {state === "paused" && (
            <Button
              icon={RefreshCw}
              onClick={() => run("reapprove")}
              loading={busy === "reapprove"}
              disabled={busy !== null}
            >
              Allow it to continue
            </Button>
          )}
          <Button
            icon={Ban}
            onClick={() => run("revoke")}
            loading={busy === "revoke"}
            disabled={busy !== null}
          >
            Revoke now
          </Button>
        </div>
      )}
    </li>
  );
}

/** Approve, watch and revoke the AI tools allowed to read Gather. */
export default function ConnectedAI() {
  const pairings = useAsync(listAgentPairings, []);
  const credentials = useAsync(listAgentCredentials, []);
  const log = useAsync(() => listAgentLog(50), []);
  const projects = useAsync(listProjects, []);

  // New requests arrive while the screen is open; keep it current.
  useEffect(() => {
    const timer = window.setInterval(() => {
      pairings.reload();
      credentials.reload();
      log.reload();
    }, REFRESH_MS);
    return () => window.clearInterval(timer);
    // eslint-disable-next-line react-hooks/exhaustive-deps
  }, []);

  const refreshAll = () => {
    pairings.reload();
    credentials.reload();
    log.reload();
  };

  const projectList = projects.data ?? [];
  const projectNames = new Map(projectList.map((p) => [p.id, p.name]));
  const waiting = pairings.data?.items ?? [];
  const items = credentials.data ?? [];

  const header = (
    <Toolbar
      title="Connected AI"
      icon={PlugZap}
      count={waiting.length > 0 ? waiting.length : undefined}
    />
  );

  if ((pairings.loading && !pairings.data) || (credentials.loading && !credentials.data)) {
    return (
      <>
        {header}
        <div className="page">
          <div className="page-inner page-narrow">
            <Skeleton rows={3} variant="card" />
          </div>
        </div>
      </>
    );
  }

  const loadError = pairings.error ?? credentials.error;

  return (
    <>
      {header}
      <div className="page">
        <div className="page-inner page-narrow">
          <p className="page-lede">
            Let an AI tool you trust read part of Gather — never write to it. Everything stays on
            this computer, access ends on its own, and you can revoke it at any moment.
          </p>
          <Callout tone="accent" icon={ShieldCheck} title="What an approved AI can and can't do">
            It can search statements within the projects you pick, and see short quotes and sources
            if you allow it. It can't change anything, can't see photos, and can't see files you've
            retracted. Gather logs each request as a fingerprint — never the question itself.
          </Callout>
          {loadError && <Callout title="Couldn't load Connected AI">{loadError}</Callout>}

          <h2 className="section-label">Waiting for your approval</h2>
          {waiting.length === 0 ? (
            <p className="hint">
              Nothing is waiting. When an AI asks to connect, it appears here with a pairing code.
            </p>
          ) : (
            <ul className="agents-list">
              {waiting.map((p) => (
                <PairingCard
                  key={p.id}
                  pairing={p}
                  projects={projectList}
                  projectsReady={projects.data !== null}
                  projectsError={projects.error}
                  onRetryProjects={projects.reload}
                  availableScopes={pairings.data?.available_scopes ?? []}
                  onDone={refreshAll}
                />
              ))}
            </ul>
          )}

          <h2 className="section-label">Connected</h2>
          {items.length === 0 ? (
            <EmptyState icon={PlugZap} title="No AI is connected" compact>
              Approved tools will be listed here with what they may read and when it ends.
            </EmptyState>
          ) : (
            <ul className="agents-list">
              {items.map((c) => (
                <CredentialCard
                  key={c.id}
                  credential={c}
                  projectNames={projectNames}
                  onChanged={refreshAll}
                />
              ))}
            </ul>
          )}

          <h2 className="section-label">Recent requests</h2>
          {log.error && <Callout>{log.error}</Callout>}
          {(log.data ?? []).length === 0 ? (
            <p className="hint">No requests yet.</p>
          ) : (
            <table className="agent-log">
              <thead>
                <tr>
                  <th>When</th>
                  <th>Who</th>
                  <th>Result</th>
                  <th>Returned</th>
                </tr>
              </thead>
              <tbody>
                {(log.data ?? []).map((e) => (
                  <tr key={e.id}>
                    <td>
                      <When iso={e.at} />
                    </td>
                    <td>{e.client_name ?? "Unknown caller"}</td>
                    <td>
                      <Badge tone={OUTCOME[e.outcome]?.tone ?? "neutral"}>
                        {OUTCOME[e.outcome]?.label ?? e.outcome.replace(/_/g, " ")}
                      </Badge>{" "}
                      {e.reason && <span className="muted">{e.reason.replace(/_/g, " ")}</span>}
                    </td>
                    <td className="num">{e.result_count ?? "—"}</td>
                  </tr>
                ))}
              </tbody>
            </table>
          )}
        </div>
      </div>
    </>
  );
}
