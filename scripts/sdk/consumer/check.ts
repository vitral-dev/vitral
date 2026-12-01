// Type check of the installed tarballs, from a project outside the repo (scripts/sdk/pack.sh copies
// this file there). Every entry must resolve to its `.d.ts`, and the sibling types must line up.
import { VitralClient, type Json } from "@vitral-dev/client";
import { VitralProvider, useQuery } from "@vitral-dev/client/react";
import { VitralHttpClient } from "@vitral-dev/client/http";
import { createVitralAuth, VitralAuthError, type VitralAuthClient } from "@vitral-dev/auth";
import { VitralAuthProvider } from "@vitral-dev/auth/react";
import { createVitralAuthServer } from "@vitral-dev/auth/server";
import { createOrgsClient, ORGS_ERROR_CODES } from "@vitral-dev/orgs";
import { createTranslator, type AuthClient } from "@vitral-dev/auth-ui/core";
import { AuthUIProvider } from "@vitral-dev/auth-ui/react";
import { createVitralAdapter } from "@vitral-dev/auth-ui/vitral";
import { createBetterAuthAdapter } from "@vitral-dev/auth-ui/better-auth";
import { OrgsProvider } from "@vitral-dev/auth-ui/orgs";

const client: VitralClient = new VitralClient("ws://127.0.0.1:3000/ws");
const args: Json = { ok: true };
// The adapter takes the client of the installed `@vitral-dev/auth`: one type, not two copies.
const auth: VitralAuthClient = createVitralAuth({ url: "http://127.0.0.1:3000", storage: "memory" });
const adapter: AuthClient = createVitralAdapter({ auth });

export const used = [
  client,
  args,
  adapter,
  VitralProvider,
  useQuery,
  VitralHttpClient,
  VitralAuthError,
  VitralAuthProvider,
  createVitralAuthServer,
  createOrgsClient,
  ORGS_ERROR_CODES,
  createTranslator,
  AuthUIProvider,
  createBetterAuthAdapter,
  OrgsProvider,
];
