// Server entry of the Resend app (@vitral-dev/resend). Hand-written and committed; the CLI bundles
// this file, and the relative imports below, as the app's own unit. It only imports the action
// files: one file per action in actions/, shared code in lib/. Type-checked against
// scenes/vitral.d.ts and cli/src/component-globals.d.ts by tsconfig.server.json.
import "./actions/send-email";
