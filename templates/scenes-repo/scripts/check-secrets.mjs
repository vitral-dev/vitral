// Fails if a file of this repository holds something shaped like a Vitral credential.
// Plain Node, no dependencies:
//
//   node scripts/check-secrets.mjs            # the files git tracks or would add; every file if this is not a git repo
//   node scripts/check-secrets.mjs <dir>      # every file under <dir>
//
// What it looks for (the prefixes are the engine's: src/apikeys.rs, src/adminkeys.rs):
//   - a server key `vtk_...` or a data-browser key `vak_...`;
//   - a JWT (three base64url parts starting `eyJ`), such as a guest token from scripts/dev-identity.ts;
//   - the private half of a JWK (`"d": "..."`);
//   - an engine credential variable (VITRAL_ADMIN_TOKEN, VITRAL_KEY, VITRAL_MASTER_KEY, ...) set to a
//     literal value instead of a reference to the environment.
//
// Allowed: a reference (`${VITRAL_ADMIN_TOKEN}`, `$VITRAL_KEY`, `<token>`), the engine's public
// development token, and any line that carries the marker `vitral-secrets:allow` (say why next to it).
// Findings print file:line and the kind, never the value. Exit code 1 if there is any.
import { execFileSync } from "node:child_process";
import { readdirSync, readFileSync, statSync } from "node:fs";
import { join, relative, resolve } from "node:path";
import { fileURLToPath } from "node:url";

export const ALLOW_MARKER = "vitral-secrets:allow";
/** `DEV_ADMIN_TOKEN` of the engine (src/admin.rs): public on purpose, the engine refuses it off loopback. */
const PUBLIC_DEV_TOKEN = "vitral-dev-admin-token-do-not-use";

/** Names of engine credential variables (the last three are patterns); the repo test checks them against the engine. */
export const CREDENTIAL_VARS = [
  "VITRAL_ADMIN_TOKEN",
  "VITRAL_METRICS_TOKEN",
  "VITRAL_KEY",
  "VITRAL_MASTER_KEY",
  "VITRAL_ALERT_EMAIL_TOKEN",
  "VITRAL_ALERT_WEBHOOK_SECRET",
  "VITRAL_EFFECTS_REDACT_SECRET",
  "VITRAL_OAUTH_[A-Z]+_CLIENT_SECRET",
  "VITRAL_OAUTH_[A-Z]+_TOKEN",
  "VITRAL_ENV_[A-Z0-9_]+",
];

/** [kind, regex]. A regex with a capture group checks that group (the value) against the placeholders. */
const PATTERNS = [
  ["server key (vtk_)", /\bvtk_[A-Za-z0-9]{8,}/],
  ["data-browser key (vak_)", /\bvak_[A-Za-z0-9]{8,}/],
  ["JWT", /\beyJ[A-Za-z0-9_-]{8,}\.[A-Za-z0-9_-]{8,}\.[A-Za-z0-9_-]{8,}/],
  ["private JWK (d)", /"d"\s*:\s*"[A-Za-z0-9_-]{32,}"/],
  [
    "credential variable with a literal value",
    new RegExp(String.raw`\b(?:${CREDENTIAL_VARS.join("|")})["']?\s*[:=]\s*["']?([^\s"',;#]{8,})`),
  ],
];

/** A value that is a reference or a stand-in, not a credential. */
export function isPlaceholder(value) {
  return (
    value === PUBLIC_DEV_TOKEN ||
    /^\$/.test(value) || // $NAME, ${NAME}, ${env:NAME}
    /^[<[{(].*[>\]})]$/.test(value) || // <token>, [token]
    /^(x+|\.+|\*+|-+|your[-_].*|changeme|example|secret|token)$/i.test(value)
  );
}

/** The findings of one file's text: `{ line, kind }`, in line order. */
export function scanText(text) {
  const found = [];
  text.split("\n").forEach((line, i) => {
    if (line.includes(ALLOW_MARKER)) return;
    for (const [kind, re] of PATTERNS) {
      const m = re.exec(line);
      if (m === null) continue;
      if (m[1] !== undefined && isPlaceholder(m[1])) continue;
      found.push({ line: i + 1, kind });
      break;
    }
  });
  return found;
}

const SKIP_DIRS = new Set([".git", "node_modules", "generated"]);

function walk(dir) {
  const out = [];
  for (const name of readdirSync(dir)) {
    if (SKIP_DIRS.has(name)) continue;
    const path = join(dir, name);
    if (statSync(path).isDirectory()) out.push(...walk(path));
    else out.push(path);
  }
  return out;
}

/** Files git tracks plus new ones it does not ignore (so `.env` stays out), or null outside a git repo. */
function gitFiles(root) {
  try {
    const out = execFileSync("git", ["ls-files", "-z", "--cached", "--others", "--exclude-standard"], {
      cwd: root,
      stdio: ["ignore", "pipe", "ignore"],
    });
    return out
      .toString("utf8")
      .split("\0")
      .filter((f) => f !== "")
      .map((f) => join(root, f));
  } catch {
    return null;
  }
}

/** Scans `root`; the paths in the result are relative to it. A file with a NUL byte is binary and skipped. */
export function scanDir(root, { useGit = true } = {}) {
  const files = (useGit ? gitFiles(root) : null) ?? walk(root);
  const findings = [];
  for (const path of files) {
    let text;
    try {
      if (!statSync(path).isFile()) continue;
      const buf = readFileSync(path);
      if (buf.includes(0)) continue;
      text = buf.toString("utf8");
    } catch {
      continue; // listed by git but deleted in the working tree
    }
    for (const f of scanText(text)) findings.push({ file: relative(root, path), ...f });
  }
  return findings;
}

if (process.argv[1] !== undefined && resolve(process.argv[1]) === fileURLToPath(import.meta.url)) {
  const dir = process.argv[2];
  const root = resolve(dir ?? ".");
  const findings = scanDir(root, { useGit: dir === undefined });
  for (const f of findings) console.error(`${f.file}:${f.line}: ${f.kind}`);
  if (findings.length > 0) {
    console.error(
      `check-secrets: ${findings.length} finding(s). Keep credentials in the environment, never in a file. ` +
        `If a value is not a credential, put "${ALLOW_MARKER}" and the reason on its line.`,
    );
    process.exit(1);
  }
  console.log("check-secrets: no credential-shaped value found");
}
