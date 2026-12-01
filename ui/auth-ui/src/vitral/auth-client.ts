// The one place that loads the Vitral auth client (`@vitral-dev/auth`). Inside this repo it
// resolves to `client/auth` through `paths` in tsconfig.json; from a tarball, to the installed peer.
// Never `@vitral-dev/auth/react`: its `react` would be a second copy outside this package.
// Named re-exports, not `export *`: Bun's bundler drops the namespace of `export *` from an
// external package (scripts/sdk/build.ts fails the build if that comes back).
export {
  VitralAuthError,
  createVitralAuth,
  createVitralProxyAuth,
  type SignInResult,
  type VitralAuthClient,
  type VitralAuthErrorCode,
} from "@vitral-dev/auth";
