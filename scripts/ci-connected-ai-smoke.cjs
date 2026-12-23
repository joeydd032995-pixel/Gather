// Black-box UI check for the Connected AI screen: real React app, API responses faked.
const assert = require("node:assert/strict");
const fs = require("node:fs");
const path = require("node:path");
const { spawn, execFileSync } = require("node:child_process");
const cli = fs.realpathSync(execFileSync("which", ["playwright"], { encoding: "utf8" }).trim());
const { chromium } = require(path.dirname(cli));
const root = path.resolve(__dirname, "..");
const vite = spawn("npm", ["--prefix", "apps/desktop", "run", "dev", "--",
    "--host", "127.0.0.1", "--port", "1420", "--strictPort"],
    { cwd: root, stdio: "inherit" });
const cors = {
    "access-control-allow-origin": "*",
    "access-control-allow-methods": "GET,POST,OPTIONS",
    "access-control-allow-headers": "Content-Type,Authorization",
};
const hour = 3600000;
const at = ms => new Date(Date.now() + ms).toISOString();
let browser;

async function waitFor(check, label, timeout = 20000) {
    const deadline = Date.now() + timeout;
    while (Date.now() < deadline) {
        const result = await check();
        if (result) return result;
        await new Promise(resolve => setTimeout(resolve, 100));
    }
    throw new Error("Timed out: " + label);
}

(async () => {
    try {
        await waitFor(async () => {
            try { return (await fetch("http://127.0.0.1:1420")).ok; } catch { return false; }
        }, "Vite startup");
        browser = await chromium.launch({ headless: true });
        const page = await browser.newPage();
        const errors = [];
        const remote = [];
        const posts = [];
        let pairings = [{
            id: "pair-1", client_name: "Research assistant", pairing_code: "K7Q-92M",
            requested_scopes: ["read:units", "read:provenance"],
            created_at: at(-60000), expires_at: at(540000),
        }];
        const credentials = [{
            id: "cred-paused", client_name: "Noisy agent", scopes: ["read:units"],
            project_ids: [], all_projects: true, created_at: at(-2 * hour),
            expires_at: at(hour), revoked_at: null, last_used_at: at(-30000),
            needs_reapproval: true, reapproval_reason: "More than 20 requests in a minute.",
            distinct_units_returned: 311,
        }];
        page.on("pageerror", error => errors.push(error.message));
        page.on("request", request => {
            if (!request.url().startsWith("http://127.0.0.1:")) remote.push(request.url());
        });
        await page.route("http://127.0.0.1:7601/**", async route => {
            const request = route.request();
            const url = new URL(request.url());
            const send = value => route.fulfill({
                status: 200, contentType: "application/json", headers: cors,
                body: JSON.stringify(value),
            });
            if (request.method() === "OPTIONS") return route.fulfill({ status: 204, headers: cors });
            if (url.pathname === "/healthz" || url.pathname === "/readyz") return send({});
            if (request.method() === "POST") {
                posts.push({ path: url.pathname, body: request.postDataJSON() });
                if (url.pathname.endsWith("/approve")) pairings = [];
                if (url.pathname.endsWith("/revoke")) credentials[0].revoked_at = at(0);
                return send({});
            }
            if (url.pathname.endsWith("/agent-access/pairings")) {
                return send({
                    items: pairings,
                    available_scopes: ["read:units", "read:provenance", "read:contradictions"],
                });
            }
            if (url.pathname.endsWith("/agent-access/credentials")) return send({ items: credentials });
            if (url.pathname.endsWith("/agent-access/log")) {
                const row = (id, outcome, reason) => ({
                    id, at: at(-id * 1000), credential_id: null, client_name: "Research assistant",
                    endpoint: "/agent/v1/x", outcome, reason, scopes: null, result_count: null,
                    latency_ms: null,
                });
                return send({ items: [row(1, "pairing_requested", null),
                                      row(2, "credential_issued", null),
                                      row(3, "denied", "rate_limited")] });
            }
            if (url.pathname.endsWith("/projects")) {
                return send({ items: [{ id: "proj-1", name: "Thesis notes" },
                                      { id: "proj-2", name: "Home renovation" }] });
            }
            return send({ items: [] });
        });
        await page.goto("http://127.0.0.1:1420");
        await page.getByRole("button", { name: /Connected AI/ }).first().click();

        // Approval needs at least one project (or an explicit "everything").
        const approve = page.getByRole("button", { name: /Approve read-only access/ });
        await approve.waitFor();
        assert.equal(await approve.isDisabled(), true, "approve must wait for a project choice");
        await page.getByText("K7Q-92M").waitFor();
        await page.getByLabel("Thesis notes").check();
        assert.equal(await approve.isDisabled(), false);
        // Without read:units a credential could never be used, so approval is blocked.
        await page.getByLabel(/^Statements/).uncheck();
        assert.equal(await approve.isDisabled(), true, "approve must require read:units");
        await page.getByLabel(/^Statements/).check();
        assert.equal(await approve.isDisabled(), false);
        await page.getByRole("radio", { name: "12 hours" }).click();
        await page.getByLabel(/Disagreements/).check();
        await approve.click();
        await waitFor(() => posts.some(p => p.path.endsWith("/pairings/pair-1/approve")), "approve call");
        const approval = posts.find(p => p.path.endsWith("/approve")).body;
        assert.deepEqual({ ...approval, scopes: [...approval.scopes].sort() }, {
            lifetime_hours: 12,
            scopes: ["read:contradictions", "read:provenance", "read:units"],
            project_ids: ["proj-1"],
            all_projects: false,
        });
        console.log("PASS: approval sends only the chosen scopes, project and lifetime");

        // Only denied requests are shown as refusals; pairing events keep their own labels.
        await page.getByText("Asked to connect").waitFor();
        await page.getByText("Access granted").waitFor();
        assert.equal(await page.getByText("Refused", { exact: true }).count(), 1);
        console.log("PASS: audit log labels pairing events apart from refusals");

        // A paused credential offers re-approval and revocation.
        await page.getByText("Paused until you confirm").waitFor();
        await page.getByRole("button", { name: /Allow it to continue/ }).click();
        await waitFor(() => posts.some(p => p.path.endsWith("/credentials/cred-paused/reapprove")),
                      "reapprove call");
        await page.getByRole("button", { name: /Revoke now/ }).click();
        await waitFor(() => posts.some(p => p.path.endsWith("/credentials/cred-paused/revoke")),
                      "revoke call");
        await page.getByText("Revoked", { exact: true }).waitFor();
        console.log("PASS: paused credential can be re-approved and revoked");

        assert.deepEqual(errors, [], "Frontend runtime errors");
        assert.deepEqual(remote, [], "Frontend requested a non-loopback resource");
        console.log("PASS: Connected AI screen regression");
    } finally {
        if (browser) await browser.close();
        vite.kill("SIGTERM");
    }
})().catch(error => { console.error(error); process.exitCode = 1; });
