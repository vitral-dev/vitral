import { useEffect, useMemo } from "react";
import { createSessionClient, type SessionClient } from "../../client/session";
import { format, useConsoleMessages } from "../../i18n/context";
import type { ConsoleDefinition, ModuleRenderContext } from "../../registry";
import { LoginPage } from "./LoginPage";
import { navigate, safeNext, useConsoleLocation } from "./router";
import { ConsoleRuntimeContext, type ConsoleRuntime } from "./runtime";
import { moduleTitle, Shell, type ShellLabels } from "./Shell";

/**
 * `editionLabel`, `identityLabel`, and `identityTitle` go to the shell;
 * omitted, they come from the message catalog. To translate the console,
 * wrap it in `ConsoleMessagesProvider` (`@vitral-dev/console/i18n`).
 */
export interface ConsoleAppProps extends ShellLabels {
  console: ConsoleDefinition;
  /** Operator session calls. Default: the console server's `/api/session`. */
  session?: SessionClient;
  /** Passed to `Shell`: the sidebar's Vitral Cloud links. Default `false`. */
  upsell?: boolean;
}

/**
 * The whole console: `/login`, then the shell with the module that owns the
 * current path. Routes and navigation come only from `console`.
 */
export function ConsoleApp({ console: definition, session, upsell = false, editionLabel, identityLabel, identityTitle }: ConsoleAppProps) {
  const client = useMemo(() => session ?? createSessionClient(), [session]);
  const location = useConsoleLocation();
  const messages = useConsoleMessages();
  const t = messages.shell;

  const runtime = useMemo<ConsoleRuntime>(
    () => ({
      onUnauthorized() {
        const here = `${window.location.pathname}${window.location.search}`;
        if (window.location.pathname === "/login") return;
        navigate(`/login?next=${encodeURIComponent(here)}`, { replace: true });
      },
      async signOut() {
        await client.signOut();
        navigate("/login", { replace: true });
      },
    }),
    [client],
  );

  const isLogin = location.pathname === "/login";
  const atRoot = location.pathname === "/";
  const active = isLogin ? null : definition.resolve(location.pathname);
  const title = isLogin
    ? t.login.documentTitle
    : active
      ? moduleTitle(active, messages)
      : atRoot
        ? t.homeTitle
        : t.notFoundTitle;
  const documentTitle = format(t.documentTitle, { title });

  useEffect(() => {
    if (atRoot && definition.home) navigate(definition.home, { replace: true });
  }, [atRoot, definition.home]);

  useEffect(() => {
    document.title = documentTitle;
  }, [documentTitle]);

  if (isLogin) {
    return (
      <LoginPage
        session={client}
        onSignedIn={() => navigate(safeNext(location.search) ?? definition.home ?? "/", { replace: true })}
      />
    );
  }

  const context: ModuleRenderContext = { pathname: location.pathname, search: location.search, navigate };
  return (
    <ConsoleRuntimeContext.Provider value={runtime}>
      <Shell
        console={definition}
        active={active}
        onSignOut={() => void runtime.signOut()}
        upsell={upsell}
        editionLabel={editionLabel}
        identityLabel={identityLabel}
        identityTitle={identityTitle}
      >
        {active ? (
          active.render(context)
        ) : atRoot ? (
          definition.home === null && <EmptyState title={t.homeTitle} text={t.noModules} />
        ) : (
          <EmptyState title={t.notFoundTitle} text={t.notFoundText} />
        )}
      </Shell>
    </ConsoleRuntimeContext.Provider>
  );
}

function EmptyState({ title, text }: { title: string; text: string }) {
  return (
    <div className="vc-empty">
      <h1>{title}</h1>
      <p>{text}</p>
    </div>
  );
}
