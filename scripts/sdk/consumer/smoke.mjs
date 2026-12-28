// Runtime smoke of the installed tarballs under plain Node ESM (not bundler): every entry loads and
// exports what it should. scripts/sdk/pack.sh copies this file outside the repo.
import assert from "node:assert/strict";
import { readFileSync } from "node:fs";

const expect = {
  "@vitral-dev/client": ["VitralClient", "VitralMutationError", "makeApi"],
  "@vitral-dev/client/react": ["VitralProvider", "useQuery", "useMutation"],
  "@vitral-dev/client/http": ["VitralHttpClient", "VitralHttpError"],
  "@vitral-dev/auth": ["createVitralAuth", "VitralAuthError", "createVitralProxyAuth"],
  "@vitral-dev/auth/react": ["VitralAuthProvider", "useAuth"],
  "@vitral-dev/auth/server": ["createVitralAuthServer"],
  "@vitral-dev/orgs": ["createOrgsClient", "ORGS_ERROR_CODES"],
  "@vitral-dev/auth-ui/core": ["createTranslator", "AUTH_ERROR_CODES"],
  "@vitral-dev/auth-ui/react": ["AuthUIProvider", "AccountProvider", "AccountProfile", "SecuritySettings"],
  "@vitral-dev/auth-ui/vitral": ["createVitralAdapter", "createVitralAccountAdapter"],
  "@vitral-dev/auth-ui/better-auth": ["createBetterAuthAdapter"],
  "@vitral-dev/auth-ui/orgs": ["OrgsProvider", "OrganizationMembers", "ORGS_ERROR_CODES"],
};

for (const [spec, names] of Object.entries(expect)) {
  const mod = await import(spec);
  for (const name of names) assert.ok(mod[name] !== undefined, `${spec} does not export ${name}`);
}

// One copy of each sibling: auth-ui re-exports the installed peers, not a bundled duplicate.
const orgs = await import("@vitral-dev/orgs");
const uiOrgs = await import("@vitral-dev/auth-ui/orgs");
assert.equal(uiOrgs.ORGS_ERROR_CODES, orgs.ORGS_ERROR_CODES);

const en = await import("@vitral-dev/auth-ui/messages/en.json", { with: { type: "json" } });
assert.equal(typeof en.default, "object");

const css = readFileSync(new URL(import.meta.resolve("@vitral-dev/auth-ui/styles/claude-button.css")), "utf8");
assert.match(css, /\.claude-button \{/);

const runtime = process.versions.bun ? `Bun ${process.versions.bun}` : `Node ${process.version}`;
console.log(`smoke: ${Object.keys(expect).length} entries load under ${runtime}`);
